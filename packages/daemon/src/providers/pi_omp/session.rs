use super::{
    catalog,
    events::Mapper,
    history,
    host_tools::Router,
    launch, thinking_selector,
    transport::{CommandError, RequestError, Transport},
};
use crate::providers::api::{
    AgentSession, EventSink, HistoryCoverage, LaunchContext, PromptAck, PromptAckFuture,
    PromptDeliveryError, ProviderSpec, RewindTarget, UnloadReadiness,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    sync::{Notify, mpsc, oneshot, watch},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

mod btw;
pub(super) mod omp_controls;

const MAPPER_POLL_INTERVAL: Duration = Duration::from_millis(250);
const RPC_POLL_INTERVAL: Duration = Duration::from_secs(3);
const MAX_ROSTER_POLL_INTERVAL: Duration = Duration::from_secs(24);
const FIRST_SETTLE_RETRY: Duration = Duration::from_millis(100);
const OMP_CANCEL_TIMEOUT: Duration = Duration::from_secs(12);

// Reproject saved Eval blocks as local image URLs, not base64 or blob IDs.
fn omp_revision(native: Value) -> Value {
    json!({"native":native, "projectionVersion":5})
}

fn next_settle_retry(delay: Duration) -> Duration {
    (delay * 2).min(RPC_POLL_INTERVAL)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RpcPollKind {
    Usage,
    Roster {
        generation: u64,
        prompt_epoch: u64,
        child_epoch: u64,
    },
}

struct RpcPoll {
    kind: RpcPollKind,
    due: Instant,
    interval: Duration,
}

impl RpcPoll {
    fn new(kind: RpcPollKind, now: Instant) -> Self {
        Self {
            kind,
            due: now + RPC_POLL_INTERVAL,
            interval: RPC_POLL_INTERVAL,
        }
    }

    fn advance(&mut self, now: Instant) {
        // Native lifecycle events cover normal exits. The roster is a
        // bounded fallback for missed exits or session-local registry resets.
        if matches!(self.kind, RpcPollKind::Roster { .. }) {
            self.interval = (self.interval * 2).min(MAX_ROSTER_POLL_INTERVAL);
        }
        self.due = now + self.interval;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OmpStopScope {
    Session,
    LateWorker,
}

struct OmpTaskJobs {
    command: String,
    entries: Vec<(String, String)>,
}

#[derive(Default)]
struct OmpChildren {
    // Agent ids are session-local. A revived id can belong to another tool call.
    owners: HashMap<String, String>,
    // OMP falls back to the session file when an extension omits the spawning call.
    files: HashMap<String, String>,
    // One task call can have several workers, including some not registered yet.
    calls: HashSet<String>,
    task_jobs: Option<OmpTaskJobs>,
}

impl OmpChildren {
    fn observe_mapper(&mut self, mapper: &Mapper) {
        self.calls
            .extend(mapper.omp_task_calls().map(str::to_owned));
        for id in mapper.running_omp_children() {
            let owner = mapper.omp_owner(&id).unwrap_or_default();
            let captured = self.owners.entry(id).or_default();
            if captured.is_empty() {
                owner.clone_into(captured);
            }
        }
    }

    fn remember_calls(&mut self) {
        self.calls.extend(
            self.owners
                .values()
                .filter(|owner| !owner.is_empty())
                .cloned(),
        );
    }

    fn register(&mut self, id: &str, owner: &str, payload: &Value) {
        if owner.is_empty()
            && let Some(file) = payload["sessionFile"].as_str()
        {
            self.files.insert(id.to_owned(), file.to_owned());
        }
        self.owners.insert(id.to_owned(), owner.to_owned());
    }

    fn includes(&self, id: &str, owner: &str, file: Option<&String>, scope: OmpStopScope) -> bool {
        match self.owners.get(id) {
            Some(prior) => {
                owner == prior && self.files.get(id).is_none_or(|saved| Some(saved) == file)
            }
            None if owner.is_empty() => scope == OmpStopScope::Session,
            None => self.calls.contains(owner),
        }
    }
}

struct State {
    config: Value,
    native: Value,
    mode: Option<String>,
    active: Option<String>,
    mapper: Mapper,
    tree_entries: Vec<Value>,
    context_entries: Vec<Value>,
    commands: Option<Vec<Value>>,
    extension_results: HashMap<String, oneshot::Sender<Result<Value>>>,
    omp_compaction: Option<oneshot::Sender<Result<()>>>,
    omp_command: Option<CommandOutput>,
    btw: btw::Btw,
    features: Arc<[Value]>,
    controls: omp_controls::SessionControls,
    account: Option<(String, Value)>,
    usage_analytics: Option<(String, String, Value)>,
    account_command_available: bool,
    initializing_omp: bool,
    pending_account: Option<tokio_util::sync::DropGuard>,
    background_jobs: Vec<Value>,
    catalog_command_available: bool,
    models: Option<Vec<Value>>,
    auto_retry: Option<bool>,
    refresh_after_prompt: bool,
    login_responses: HashSet<String>,
    shown_queue: Option<Value>,
    // Only the --session launch argument can select an implicit OMP profile;
    // a newly created file under --session-dir does not change the account store.
    resumed_file: Option<String>,
    dead: bool,
    prompt_epoch: u64,
    omp_child_start_epoch: u64,
    turn_has_user: bool,
    live: bool,
    operator_stopped: bool,
    // Held only through the ordered abort receipt. A timeout must disarm it.
    stopping: Option<OmpChildren>,
    stopped_task_calls: HashSet<String>,
    late_children: OmpChildren,
    settling: bool,
    settle_epoch: u64,
    /// The open run paused until outside work (a background job, child agent
    /// or peer message) resumes it; reported on the active turn.
    awaiting_work: bool,
    bridged_tools: Value,
    followed_children: HashSet<String>,
    /// The current prompt's native acknowledgement, taken once by the manager.
    acknowledgement: Option<(String, watch::Receiver<Option<PromptAck>>)>,
    /// Pi's persisted session file and live leaf from the latest entry capture.
    /// None when the runtime did not prove both (unpersisted or older Pi).
    native_leaf: Option<(String, Value)>,
}

impl State {
    fn update_features(&mut self) {
        let mut features = catalog::features(&self.native);
        if let Some((provider, feature)) = &self.account
            && self.native["model"]["provider"] == provider.as_str()
        {
            features.push(feature.clone());
        }
        self.controls.add_features(&mut features);
        if self.features.as_ref() != features.as_slice() {
            self.features = features.into();
        }
    }

    fn busy(&self) -> bool {
        self.active.is_some()
            || self.mapper.active_turn_id().is_some()
            || self.settling
            || self.mapper.has_pending_permissions()
            || !self.extension_results.is_empty()
            || self.omp_command.is_some()
            || self.controls.paused == Some(true)
            || self.btw.running()
            || !self.background_jobs.is_empty()
    }

    fn set_native(&mut self, native: Value) {
        if self.native["sessionId"] != native["sessionId"]
            || self.native["model"]["provider"] != native["model"]["provider"]
        {
            self.pending_account = None;
        }
        if self.native["sessionId"] != native["sessionId"] {
            self.account = None;
            self.btw = Default::default();
            self.controls = Default::default();
        }
        self.native = native;
        self.update_features();
    }

    fn info(&self, provider: &str) -> Value {
        let mut info = json!({"provider":provider,"sessionId":self.native["sessionId"],
            "model":catalog::model_id(&self.native["model"]).or_else(||self.config["model"].as_str().map(str::to_owned)),
            "thinkingOptionId":thinking_selector(&self.native),"modeId":self.mode,"features":self.features.as_ref()});
        // get_state is scoped to this session (including its effort ceiling).
        // An empty list must override a less restrictive workspace catalog.
        if let Some(levels) = self.native["thinkingLevels"].as_array() {
            info["extra"]["ompThinkingOptions"] = Value::Array(catalog::thinking_options(
                levels.iter().filter_map(Value::as_str),
                self.native["model"]["thinking"]["defaultLevel"].as_str(),
            ));
        }
        catalog::add_session_info(&mut info, &self.native);
        self.controls.add_info(&mut info);
        info
    }
}
struct Inner {
    spec: ProviderSpec,
    context: LaunchContext,
    state: Mutex<State>,
    runtime: Mutex<Option<Arc<Transport>>>,
    assets: Mutex<Option<launch::Assets>>,
    catalog_command: Option<String>,
    host_tools: Mutex<Option<Arc<Router>>>,
    sink: EventSink,
    /// Live rows of a child whose in-stream replay is being decided.
    holds: crate::providers::api::ChildRowHold,
    child_status: watch::Sender<HashMap<(u64, String), bool>>,
    child_files: crate::files::observer::Observers,
    closed: AtomicBool,
    generation: AtomicU64,
    /// Apply roster observations in the same order as native child frames.
    frame_gate: tokio::sync::Mutex<()>,
    maintenance_wake: Arc<Notify>,
    // Ordered frame hints for the active settle waiter (or its invalidation).
    settle_changed: watch::Sender<()>,
    operation: tokio::sync::Mutex<()>,
    manual_compaction: AtomicBool,
    compaction_started: AtomicBool,
    /// Manual compactions OMP has reported as ended; its end event precedes the
    /// RPC reply but reaches the mapper on the frame task.
    compaction_ends: watch::Sender<u64>,
    login_active: AtomicBool,
    bash_active: AtomicBool,
    usage_key: String,
    usage_env: Value,
    usage_command: Vec<String>,
}
impl Drop for Inner {
    fn drop(&mut self) {
        self.context.cancel.cancel();
    }
}
struct ModeRuntime {
    runtime: Arc<Transport>,
    receiver: mpsc::Receiver<Value>,
    state: Value,
    ui: Value,
    jobs: JobInventory,
    notice: Option<String>,
    router: Arc<Router>,
}

#[derive(Default)]
struct JobInventory {
    running: Vec<Value>,
    recent: Vec<Value>,
}

fn job_tail(text: &str, limit: usize) -> (&str, bool) {
    let start = text.ceil_char_boundary(text.len().saturating_sub(limit));
    (&text[start..], start > 0)
}

/// The private status slot is a replacement inventory, not a dock status.
fn background_jobs(frame: &Value, command: Option<&str>) -> Option<JobInventory> {
    if frame["type"] != "extension_ui_request"
        || frame["method"] != "setStatus"
        || frame["statusKey"] != command?
    {
        return None;
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Job {
        token: Option<uuid::Uuid>,
        job_id: String,
        r#type: String,
        description: String,
        command: Option<String>,
        status: String,
        started_at_ms: i64,
        finished_at_ms: Option<i64>,
        exit_code: Option<i64>,
        output: Option<String>,
        output_truncated: Option<bool>,
        tool_call_id: Option<String>,
        rerun_cwd: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct Snapshot {
        running: Vec<Job>,
        recent: Vec<Job>,
    }
    fn row(job: Job) -> Option<Value> {
        use sha1::{Digest, Sha1};
        let kind = match job.r#type.as_str() {
            "bash" => "shell",
            "eval" => "eval",
            "extension" => "extension",
            _ => return None,
        };
        let mut hash = Sha1::new();
        hash.update(job.r#type.as_bytes());
        hash.update(job.started_at_ms.to_be_bytes());
        hash.update(job.job_id.as_bytes());
        let id = format!("omp:{}", hex::encode(hash.finalize()));
        let description = &job.description[..job
            .description
            .floor_char_boundary(1024.min(job.description.len()))];
        let mut row = json!({"id":id,"kind":kind,"background":true,
            "description":description,"startedAtMs":job.started_at_ms});
        match job.status.as_str() {
            "running" => row["token"] = json!(job.token?),
            "completed" | "failed" | "cancelled" => {
                row["finishedAtMs"] = json!(job.finished_at_ms?);
            }
            _ => return None,
        }
        row["status"] = json!(if job.status == "cancelled" {
            "canceled"
        } else {
            &job.status
        });
        if let Some(command) = job.command {
            let exact = kind == "shell"
                && !command.is_empty()
                && command.len() <= 240
                && command.trim() == command
                && !command.chars().any(char::is_control);
            if exact
                && let Some(cwd) = job
                    .rerun_cwd
                    .filter(|cwd| cwd.len() <= 4096 && Path::new(cwd).is_absolute())
            {
                row["rerunCwd"] = json!(cwd);
            }
            row["command"] =
                json!(&command[..command.floor_char_boundary(1024.min(command.len()))]);
        }
        if let Some(tool_call_id) = job.tool_call_id.filter(|id| id.len() <= 512) {
            row["toolCallId"] = json!(tool_call_id);
        }
        if let Some(code) = job.exit_code {
            row["exitCode"] = json!(code);
        }
        if let Some(output) = job.output.filter(|output| !output.is_empty()) {
            let (tail, truncated) = job_tail(&output, 4096);
            row["output"] = json!(tail);
            if truncated || job.output_truncated == Some(true) {
                row["outputTruncated"] = json!(true);
            }
        }
        Some(row)
    }
    let Ok(snapshot) =
        serde_json::from_str::<Snapshot>(frame["statusText"].as_str().unwrap_or_default())
    else {
        // A replacement that can't be decoded revokes previous stop offers;
        // its disappearance does not become a cancellation in the history.
        return Some(JobInventory::default());
    };
    Some(JobInventory {
        running: snapshot
            .running
            .into_iter()
            .filter(|job| job.status == "running")
            .take(64)
            .filter_map(row)
            .collect(),
        recent: snapshot
            .recent
            .into_iter()
            .filter(|job| job.status != "running")
            .take(24)
            .filter_map(row)
            .collect(),
    })
}

// A Stop timeout drops the extension future before its own timeout expires.
// Leaving the reply slot registered would pin an otherwise idle session.
struct PendingExtension<'a> {
    state: &'a Mutex<State>,
    id: &'a str,
}
impl Drop for PendingExtension<'_> {
    fn drop(&mut self) {
        self.state.lock().unwrap().extension_results.remove(self.id);
    }
}

// OMP's command_output is untagged. Keep one command under the operation
// gate through its ordered local result, not just the racing RPC ACK.
struct CommandOutput {
    id: String,
    text: String,
    reply: oneshot::Sender<String>,
}

struct PendingCommand<'a>(&'a Mutex<State>);

impl Drop for PendingCommand<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().omp_command = None;
    }
}

struct PendingStop<'a>(&'a Mutex<State>);

impl Drop for PendingStop<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().stopping = None;
    }
}

struct CompactionGuard<'a>(&'a Inner);

impl Drop for CompactionGuard<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().omp_compaction = None;
        if !self.0.compaction_started.load(Ordering::Acquire) {
            self.0.manual_compaction.store(false, Ordering::Release);
        }
    }
}
pub(super) struct Resume {
    pub persistence: Value,
    pub snapshot: Option<Box<history::OmpSnapshot>>,
}

enum InitialHistory {
    Pi(history::History),
    Omp(Box<history::OmpSnapshot>),
}

pub struct Session {
    inner: Arc<Inner>,
    capabilities: Value,
    history_only: bool,
    eval_images: Option<super::eval_images::Images>,
    initial_history: Mutex<Option<InitialHistory>>,
    original_persistence: Option<Value>,
    persistence_enabled: bool,
    omp_draft: bool,
    replay_revision: Mutex<Option<Value>>,
    tool_journal: Option<super::ToolJournal>,
}
impl Inner {
    async fn publish_job_history(&self, recent: Vec<Value>) -> Result<()> {
        if !recent.is_empty() {
            self.emit(json!({"type":"provider_job_history","provider":self.spec.id,"rows":recent}))
                .await?;
        }
        Ok(())
    }

    async fn update_background_jobs(&self, jobs: JobInventory) -> Result<()> {
        let changed = {
            let mut state = self.state.lock().unwrap();
            let changed = state.background_jobs != jobs.running;
            state.background_jobs = jobs.running;
            changed
        };
        self.publish_job_history(jobs.recent).await?;
        if changed {
            self.emit(json!({"type":"provider_tasks_changed","provider":self.spec.id}))
                .await?;
        }
        Ok(())
    }

    fn runtime(&self) -> Result<Arc<Transport>> {
        self.runtime
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow!("History session has no live runtime"))
    }

    fn require_no_login(&self) -> Result<()> {
        ensure!(
            !self.login_active.load(Ordering::Acquire),
            "Wait for OMP login to finish before starting another session operation"
        );
        Ok(())
    }

    async fn lock_operation(&self) -> Result<tokio::sync::MutexGuard<'_, ()>> {
        // OMP serializes login ahead of ordinary RPCs. Do not queue a native
        // operation while holding a manager lock that the login response needs.
        self.require_no_login()?;
        let gate = self.operation.lock().await;
        self.require_no_login()?;
        Ok(gate)
    }

    fn compaction_end_count(&self) -> u64 {
        *self.compaction_ends.borrow()
    }
    /// Whether OMP reported a manual compaction outcome after `seen`. OMP emits the
    /// end event before its RPC reply, but replies bypass the frame task, so a
    /// failed request waits briefly for the event before reporting on its own.
    async fn native_compaction_settled(&self, seen: u64) -> bool {
        let mut ends = self.compaction_ends.subscribe();
        tokio::time::timeout(Duration::from_secs(2), ends.wait_for(|ends| *ends > seen))
            .await
            .is_ok_and(|result| result.is_ok())
    }
    // A slash command unknown to OMP can be sent to the model as ordinary text.
    async fn require_omp_builtin(runtime: &Transport, name: &'static str) -> Result<&'static str> {
        let catalog = runtime
            .request(json!({"type":"get_available_commands"}))
            .await?;
        let builtin = |candidate: &str| {
            catalog["commands"].as_array().is_some_and(|list| {
                list.iter()
                    .any(|c| c["source"] == "builtin" && c["name"] == candidate)
            })
        };
        if matches!(name, "refresh" | "reload-plugins") && builtin("reload") {
            return Ok("reload");
        }
        ensure!(
            builtin(name),
            "OMP did not advertise its built-in /{name} command"
        );
        Ok(name)
    }

    async fn running_builtin(&self, name: &str, args: &str) -> Result<()> {
        let _gate = self.lock_operation().await?;
        let runtime = self.runtime()?;
        // The menu projection drops source and aliases, and may predate a reload.
        let catalog = runtime
            .request(json!({"type":"get_available_commands"}))
            .await?;
        let canonical = omp_controls::running_builtin(&catalog, name, args)?;
        let mut message = format!("/{canonical}");
        if !args.is_empty() {
            message.push(' ');
            message.push_str(args);
        }
        self.dispatch_builtin(&runtime, &message, true).await?;
        if omp_controls::refresh_after_command(canonical, args) {
            self.refresh_control_state().await?;
        }
        Ok(())
    }

    async fn reload_omp(&self, reload: omp_controls::Reload) -> Result<()> {
        let _gate = self.lock_operation().await?;
        let runtime = self.runtime()?;
        let message = reload.message(&runtime).await?;
        self.dispatch_builtin(&runtime, message, false).await
    }

    async fn dispatch_builtin(
        &self,
        runtime: &Transport,
        message: &str,
        allow_follow_up: bool,
    ) -> Result<()> {
        let id = uuid::Uuid::new_v4().to_string();
        let (reply, output) = oneshot::channel();
        let timeout = {
            let mut state = self.state.lock().unwrap();
            ensure!(
                state.omp_compaction.is_none()
                    && (state.active.is_none() || state.turn_has_user || state.awaiting_work),
                "Wait for the current OMP command to finish."
            );
            ensure!(
                !allow_follow_up || state.active.is_some(),
                "The OMP turn ended before command dispatch."
            );
            state.omp_command = Some(CommandOutput {
                id: id.clone(),
                text: String::new(),
                reply,
            });
            launch::timeout(&self.spec, &state.config)
        };
        let _pending = PendingCommand(&self.state);
        let mut command = json!({"type":"prompt","message":message});
        if allow_follow_up {
            // OMP executes builtins first. Only a prompt returned by the
            // builtin (e.g. /plan <task>) should join the native queue.
            command["streamingBehavior"] = json!("followUp");
        }
        let (_, ack) = runtime
            .request_with_id(id, command, Some(timeout), None::<fn()>)
            .await?;
        if ack["agentInvoked"] != false {
            ensure!(
                allow_follow_up,
                "OMP did not confirm local {message} dispatch"
            );
            // A queued prompt has no local completion fence. Its eventual
            // prompt_result cannot own or end the foreground turn.
            if let Some(pending) = self.state.lock().unwrap().omp_command.take() {
                let _ = pending.reply.send(pending.text);
            }
        }
        let text = tokio::time::timeout(timeout, output)
            .await
            .context("Timed out waiting for OMP command output")?
            .context("OMP exited during command dispatch")?;
        if text.is_empty() {
            ensure!(allow_follow_up, "OMP did not report a reload result");
            return Ok(());
        }
        self.out_of_band_message(text).await
    }

    async fn compact_omp(&self, instructions: &str) -> Result<()> {
        let gate = self.lock_operation().await?;
        let runtime = self.runtime()?;
        // OMP 19.5 awaits the `compact` RPC on its serial command queue,
        // blocking even abort. The built-in runs the same native compactor
        // in the background and takes the host abort signal.
        Self::require_omp_builtin(&runtime, "compact").await?;
        ensure!(
            !self.bash_active.load(Ordering::Acquire),
            "Wait for the running /bash command to finish or use /bash-stop before compacting."
        );
        let (reply, outcome) = oneshot::channel();
        self.state.lock().unwrap().omp_compaction = Some(reply);
        let message = if instructions.is_empty() {
            "/compact".to_owned()
        } else {
            format!("/compact {instructions}")
        };
        let ack = runtime
            .request(json!({"type":"prompt","message":message}))
            .await?;
        ensure!(
            ack["agentInvoked"] == false,
            "OMP did not confirm local /compact dispatch"
        );
        drop(gate);
        tokio::select! {
            _ = self.context.cancel.cancelled() => bail!("OMP compaction cancelled"),
            result = outcome => result.context("OMP exited during compaction")??,
        }
        self.poll_usage(None).await;
        Ok(())
    }

    fn session_info_event(&self, state: &State) -> Value {
        json!({"type":"model_changed","provider":self.spec.id,"runtimeInfo":state.info(&self.spec.id)})
    }

    async fn set_plan_mode(&self, enabled: bool) -> Result<()> {
        let _gate = self.lock_operation().await?;
        let native = self.refresh().await?;
        self.require_idle(&native, "changing plan mode")?;
        let current = native["planModeEnabled"]
            .as_bool()
            .context("OMP plan mode is unavailable")?;
        if current != enabled {
            let runtime = self.runtime()?;
            Self::require_omp_builtin(&runtime, "plan").await?;
            let message = if enabled { "/plan on" } else { "/plan off" };
            let ack = runtime
                .request(json!({"type":"prompt","message":message}))
                .await?;
            ensure!(
                ack["agentInvoked"] == false,
                "OMP did not confirm local {message} dispatch"
            );
            // A refused local command can still have a successful transport ACK.
            let after = self.refresh().await?;
            ensure!(
                after["planModeEnabled"] == enabled,
                "OMP declined {message}. Check the session's plan settings and active goal."
            );
        }
        Ok(())
    }

    async fn refresh(&self) -> Result<Value> {
        let state = self.runtime()?.request(json!({"type":"get_state"})).await?;
        self.state.lock().unwrap().set_native(state.clone());
        Ok(state)
    }
    /// Whether the run of `turn` waits for outside work before its next model loop.
    fn waiting_event(&self, turn: Option<String>, awaiting: bool) -> Value {
        json!({"type":"turn_waiting","provider":self.spec.id,"turnId":turn,"waitingFor":awaiting.then_some("background_work")})
    }
    async fn emit(&self, event: Value) -> Result<()> {
        let session_ended = event["sessionEnded"] == true;
        let descriptor = (event["type"] == "provider_subagent")
            .then(|| &event["event"])
            .filter(|event| matches!(event["type"].as_str(), Some("upsert" | "remove")))
            .and_then(|event| {
                let terminal = match event["status"].as_str() {
                    Some("running") => false,
                    Some("completed" | "failed" | "canceled") => true,
                    _ if event["type"] == "remove" => true,
                    _ => return None,
                };
                Some((
                    (
                        self.generation.load(Ordering::Acquire),
                        event["id"].as_str()?.to_owned(),
                    ),
                    terminal,
                ))
            });
        self.holds.emit(&self.sink, event).await?;
        if let Some((key, terminal)) = descriptor {
            let changed = self.child_status.send_if_modified(|statuses| {
                if statuses.get(&key) == Some(&terminal) {
                    return false;
                }
                statuses.insert(key, terminal);
                true
            });
            if changed && self.spec.family == "omp" {
                self.maintenance_wake.notify_one();
            }
        }
        if session_ended {
            self.child_status.send_modify(|statuses| {
                for terminal in statuses.values_mut() {
                    *terminal = true;
                }
            });
        }
        Ok(())
    }
    async fn out_of_band_message(&self, text: String) -> Result<()> {
        self.emit(json!({"type":"timeline","provider":self.spec.id,"item":{"type":"notification","level":"info","message":text,"metadata":{"outOfBand":true}}})).await
    }
    async fn warn(&self, message: String) -> Result<()> {
        self.emit(json!({"type":"timeline","provider":self.spec.id,"item":{"type":"notification","level":"warning","message":message}})).await
    }
    async fn accept_events(&self, events: Vec<Value>) -> Result<()> {
        for event in events {
            if matches!(
                event["type"].as_str(),
                Some("turn_completed" | "turn_failed" | "turn_canceled")
            ) {
                let mut state = self.state.lock().unwrap();
                if event["sessionEnded"] != true
                    && event["turnId"]
                        .as_str()
                        .is_some_and(|id| state.active.as_deref() != Some(id))
                {
                    continue;
                }
                state.active = None;
                state.prompt_epoch += 1;
                if std::mem::take(&mut state.settling) {
                    self.settle_changed.send_replace(());
                }
                state.awaiting_work = false;
                self.maintenance_wake.notify_one();
            }
            self.emit(event).await?;
        }
        Ok(())
    }
    /// The nominal idle deadline bounds the refresh RPC itself, and every state
    /// change re-checks this runtime generation and turn after each await.
    async fn settle(
        self: Arc<Self>,
        runtime: Arc<Transport>,
        frame: Value,
        generation: u64,
        turn: Option<String>,
        epoch: u64,
        mut changed: watch::Receiver<()>,
    ) {
        let deadline = Instant::now() + Duration::from_secs(600);
        let mut delay = FIRST_SETTLE_RETRY;
        let owned = |inner: &Self, state: &State| {
            !inner.closed.load(Ordering::Acquire)
                && inner.generation.load(Ordering::Acquire) == generation
                && !state.dead
                && state.active == turn
                && state.settling
                && state.settle_epoch == epoch
        };
        loop {
            if !owned(self.as_ref(), &self.state.lock().unwrap()) {
                return;
            }
            // Do not settle between a steer being written and its admission.
            // An idle snapshot from that window would discard its client id.
            let operation = self.operation.lock().await;
            if !owned(self.as_ref(), &self.state.lock().unwrap()) {
                return;
            }
            let refreshed = if Instant::now() >= deadline {
                None
            } else {
                tokio::select! {
                    _ = self.context.cancel.cancelled() => return,
                    result = tokio::time::timeout_at(
                        deadline,
                        runtime.request(json!({"type":"get_state"})),
                    ) => result.ok(),
                }
            };
            if refreshed.is_none() {
                let _frames = self.frame_gate.lock().await;
                let mut events = Vec::new();
                {
                    let mut state = self.state.lock().unwrap();
                    if !owned(self.as_ref(), &state) {
                        return;
                    }
                    if state.mapper.active_turn_id() == turn.as_deref() {
                        events = state.mapper.undispatched_requests();
                        state.mapper.end_turn();
                    }
                }
                events.push(json!({"type":"turn_failed","provider":self.spec.id,"turnId":turn,"error":"OMP provider idle deadline exceeded"}));
                let _ = self.accept_events(events).await;
                return;
            }
            if let Some(Ok(native)) = refreshed
                && native["isStreaming"] != true
                && native["isCompacting"] != true
                && native
                    .get("isSettled")
                    .is_none_or(|settled| settled == true)
            {
                let frames = self.frame_gate.lock().await;
                let (events, refresh_controls) = {
                    let mut state = self.state.lock().unwrap();
                    if !owned(self.as_ref(), &state) {
                        return;
                    }
                    state.settling = false;
                    self.maintenance_wake.notify_one();
                    // Approval, fallback to normal speed and advisor failures can
                    // change the controls without a config_update frame.
                    let changed = catalog::session_changed(&state.native, &native);
                    state.set_native(native);
                    let mut events = state.mapper.map(&frame);
                    if changed {
                        events.insert(0, self.session_info_event(&state));
                    }
                    (events, std::mem::take(&mut state.refresh_after_prompt))
                };
                let _ = self.accept_events(events).await;
                drop(frames);
                drop(operation);
                if refresh_controls {
                    self.schedule_control_refresh(generation, true);
                }
                self.poll_usage(turn).await;
                return;
            }
            drop(operation);
            // Recent OMP emits an ordered session_settled hint. Older
            // runtimes may omit it, so keep a bounded, backed-off state check.
            tokio::select! {
                _ = self.context.cancel.cancelled() => return,
                _ = changed.changed() => {},
                _ = tokio::time::sleep_until(deadline.min(Instant::now() + delay)) => {},
            }
            delay = next_settle_retry(delay);
        }
    }
    async fn poll_usage(&self, completed_turn: Option<String>) {
        let (turn, epoch) = {
            let state = self.state.lock().unwrap();
            (state.active.clone(), state.prompt_epoch)
        };
        let Ok(runtime) = self.runtime() else {
            return;
        };
        let mut stats = runtime
            .request(json!({"type":"get_session_stats"}))
            .await
            .unwrap_or(Value::Null);
        if stats.get("tokens").is_none()
            && stats.get("cost").is_none()
            && stats.get("contextUsage").is_none()
            && let Ok(state) = runtime.request(json!({"type":"get_state"})).await
        {
            stats = json!({"contextUsage":state["contextUsage"]});
        }
        let events = {
            let mut state = self.state.lock().unwrap();
            if self.closed.load(Ordering::Acquire)
                || state.prompt_epoch != epoch
                || state.active != turn
            {
                return;
            }
            let mut events = state
                .mapper
                .map(&json!({"type":"session_stats","stats":stats}));
            if let Some(turn) = completed_turn {
                for event in &mut events {
                    event["turnId"] = json!(turn);
                }
            }
            events
        };
        let _ = self.accept_events(events).await;
        if self.spec.family == "omp" {
            self.refresh_usage_analytics(epoch).await;
        }
    }
    async fn maintain(
        weak: Weak<Self>,
        wake: Arc<Notify>,
        cancel: CancellationToken,
    ) -> Result<()> {
        let mut mapper_due = None;
        let mut rpc: Option<RpcPoll> = None;
        loop {
            let Some(inner) = weak.upgrade() else {
                return Ok(());
            };
            let (mapper_ready, rpc_kind) = {
                let state = inner.state.lock().unwrap();
                if state.dead || inner.closed.load(Ordering::Acquire) {
                    (false, None)
                } else {
                    let kind = if state.active.is_some() {
                        Some(RpcPollKind::Usage)
                    } else if inner.spec.family == "omp"
                        && !state.settling
                        && state.mapper.has_running_omp_children()
                    {
                        Some(RpcPollKind::Roster {
                            generation: inner.generation.load(Ordering::Acquire),
                            prompt_epoch: state.prompt_epoch,
                            child_epoch: state.omp_child_start_epoch,
                        })
                    } else {
                        None
                    };
                    (state.btw.pending() || state.mapper.has_pending_poll(), kind)
                }
            };
            let now = Instant::now();
            if mapper_ready {
                mapper_due.get_or_insert(now + MAPPER_POLL_INTERVAL);
            } else {
                mapper_due = None;
            }
            if rpc.as_ref().map(|poll| poll.kind) != rpc_kind {
                rpc = rpc_kind.map(|kind| RpcPoll::new(kind, now));
            }
            if mapper_due.is_some_and(|due| due <= now) {
                inner.poll_mapper().await?;
                mapper_due = Some(Instant::now() + MAPPER_POLL_INTERVAL);
                continue;
            }
            if let Some(poll) = rpc.as_mut().filter(|poll| poll.due <= now) {
                match poll.kind {
                    RpcPollKind::Usage => inner.poll_usage(None).await,
                    RpcPollKind::Roster { .. } => inner.reconcile_omp_children().await?,
                }
                poll.advance(Instant::now());
                continue;
            }
            let next = mapper_due
                .into_iter()
                .chain(rpc.as_ref().map(|poll| poll.due))
                .min();
            // No timer and no strong reference while an idle session waits for work.
            drop(inner);
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = wake.notified() => {},
                _ = async {
                    if let Some(next) = next {
                        tokio::time::sleep_until(next).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {},
            }
        }
    }

    async fn poll_mapper(self: &Arc<Self>) -> Result<()> {
        let _frames = self.frame_gate.lock().await;
        let (events, children) = {
            let mut state = self.state.lock().unwrap();
            if self.closed.load(Ordering::Acquire) || state.dead {
                return Ok(());
            }
            let mut events = state.mapper.poll();
            events.extend(state.btw.poll(&self.spec.id));
            (events, state.mapper.drain_child_sessions())
        };
        let generation = self.generation.load(Ordering::Acquire);
        for child in children {
            self.follow_child(child, generation);
        }
        self.accept_events(events).await
    }

    /// Read OMP's session-scoped roster only while we have children to reconcile.
    /// Elapsed time is not liveness: a quiet child on the roster stays running.
    async fn reconcile_omp_children(&self) -> Result<()> {
        let (generation, epoch, child_epoch, candidates, runtime) = {
            let _frames = self.frame_gate.lock().await;
            let (generation, epoch, child_epoch, candidates) = {
                let state = self.state.lock().unwrap();
                if state.active.is_some()
                    || state.settling
                    || state.dead
                    || self.closed.load(Ordering::Acquire)
                {
                    return Ok(());
                }
                (
                    self.generation.load(Ordering::Acquire),
                    state.prompt_epoch,
                    state.omp_child_start_epoch,
                    state.mapper.running_omp_children(),
                )
            };
            if candidates.is_empty() {
                return Ok(());
            }
            (generation, epoch, child_epoch, candidates, self.runtime()?)
        };
        let Some(roster) = omp_subagent_roster(&runtime, None).await else {
            return Ok(());
        };
        let active = roster.iter().map(String::as_str).collect();
        let _frames = self.frame_gate.lock().await;
        let events = {
            let mut state = self.state.lock().unwrap();
            if state.dead
                || state.active.is_some()
                || state.settling
                || state.prompt_epoch != epoch
                || state.omp_child_start_epoch != child_epoch
                || self.closed.load(Ordering::Acquire)
                || self.generation.load(Ordering::Acquire) != generation
            {
                return Ok(());
            }
            state
                .mapper
                .settle_missing_omp_children(&candidates, &active)
        };
        self.accept_events(events).await
    }
    async fn frame(self: &Arc<Self>, mut frame: Value, generation: u64) -> Result<()> {
        let _frames = self.frame_gate.lock().await;
        if self.generation.load(Ordering::Acquire) != generation
            || self.closed.load(Ordering::Acquire)
        {
            return Ok(());
        }
        if frame["type"] == "response" && frame["success"] == true {
            // A duplicate or timed-out Stop receipt cannot fence a later run.
            let Some(reply) = self.runtime()?.take_reply(&frame) else {
                return Ok(());
            };
            if frame["command"] == "abort_and_restore_queue" {
                // The reader can see the next agent_start before the waiter
                // resumes. Fence at the receipt, not on the waiting task.
                let mut state = self.state.lock().unwrap();
                let State {
                    stopping, mapper, ..
                } = &mut *state;
                if let Some(children) = stopping {
                    children.observe_mapper(mapper);
                    children.remember_calls();
                    state.operator_stopped = true;
                    state.live = false;
                }
            }
            let _ = reply.send(Ok(frame["data"].take()));
            return Ok(());
        }
        if self.spec.family == "omp" {
            match frame["type"].as_str() {
                Some("notice") if frame["source"] == "btw-history" => {
                    // An asynchronous sidecar write can fail during an unrelated turn.
                    return self
                        .emit(json!({"type":"timeline","provider":self.spec.id,"item":{
                            "type":"notification","level":frame["level"],"message":frame["message"],
                            "metadata":{"outOfBand":true}
                        }}))
                        .await;
                }
                Some("btw_delta") => {
                    if self.state.lock().unwrap().btw.delta(&frame) {
                        self.maintenance_wake.notify_one();
                    }
                    return Ok(());
                }
                Some("btw_record") => {
                    let event = self
                        .state
                        .lock()
                        .unwrap()
                        .btw
                        .record(&self.spec.id, &frame["record"]);
                    if let Some(event) = event {
                        self.emit(event).await?;
                    }
                    return Ok(());
                }
                _ => {}
            }
        }
        if self.spec.family == "omp" && frame["type"] == "manual_compaction_end" {
            self.compaction_ends.send_modify(|ends| *ends += 1);
            if let Some(reply) = self.state.lock().unwrap().omp_compaction.take() {
                let _ = reply.send(Ok(()));
            }
        }
        if self.spec.family == "omp" && frame["type"] == "session_settled" {
            if self.state.lock().unwrap().settling {
                self.settle_changed.send_replace(());
            }
            return Ok(());
        }
        if self.spec.family == "omp"
            && frame["method"] == "setStatus"
            && let Some(jobs) = background_jobs(&frame, self.account_command().as_deref())
        {
            return self.update_background_jobs(jobs).await;
        }
        // Output of an internal bridge command never belongs to the conversation. The
        // command runs under the operation gate, and its reply closes the
        // window when the reader reaches it, so the order of frames decides, not timing.
        if self.spec.family == "omp" && frame["type"] == "command_output" {
            let background = {
                let mut state = self.state.lock().unwrap();
                if !state.extension_results.is_empty() {
                    return Ok(());
                }
                if let Some(command) = &mut state.omp_command {
                    let text = super::events::command_output(&frame);
                    if command.text.is_empty() {
                        command.text = text;
                    } else if !text.is_empty() {
                        command.text.push('\n');
                        command.text.push_str(&text);
                    }
                    return Ok(());
                }
                // A rejected /compact (e.g. invalid focus for a mode) emits
                // command_output instead of entering the compaction lifecycle.
                if let Some(reply) = state.omp_compaction.take() {
                    let message = frame["text"].as_str().unwrap_or("OMP refused compaction");
                    let _ = reply.send(Err(anyhow!("{message}")));
                    return Ok(());
                }
                // A background builtin can finish after its ACK. It is not an
                // assistant message in a conversation already in progress.
                state.turn_has_user || state.awaiting_work || state.active.is_none()
            };
            if background {
                let text = super::events::command_output(&frame);
                if !text.is_empty() {
                    self.out_of_band_message(text).await?;
                }
                return Ok(());
            }
        }
        if self.spec.family == "omp" {
            let router = self.host_tools.lock().unwrap().clone();
            if let Some(router) = router
                && router.handle(&frame)
            {
                return Ok(());
            }
        }
        if self.spec.family == "omp"
            && frame["type"] == "response"
            && frame["command"] == "prompt"
            && frame["success"] == false
        {
            frame = json!({"type":"prompt_result","id":frame["id"],"agentInvoked":false,"error":frame["error"]});
        }
        if frame["type"] == "prompt_result" {
            let (events, turn, refresh_controls) = {
                let mut state = self.state.lock().unwrap();
                let Some(id) = frame["id"].as_str() else {
                    return Ok(());
                };
                if let Some(command) = state.omp_command.take_if(|pending| pending.id == id) {
                    let _ = command.reply.send(command.text);
                    return Ok(());
                }
                if state.active.as_deref() != Some(id) || state.turn_has_user || state.settling {
                    return Ok(());
                }
                // A result can describe a yield, not the end of a running
                // session. Only a prompt that never started can finish here.
                let events = state.mapper.map(&frame);
                if events.is_empty() {
                    return Ok(());
                }
                (
                    events,
                    state.active.clone(),
                    std::mem::take(&mut state.refresh_after_prompt),
                )
            };
            self.accept_events(events).await?;
            if refresh_controls {
                self.schedule_control_refresh(generation, true);
            }
            let inner = self.clone();
            tokio::spawn(async move { inner.poll_usage(turn).await });
            return Ok(());
        }
        if frame["type"] == "extension_ui_request"
            && matches!(
                frame["method"].as_str(),
                Some("input" | "select" | "confirm" | "editor" | "form")
            )
            && !self.login_active.load(Ordering::Acquire)
            && self.state.lock().unwrap().operator_stopped
        {
            // A withdrawn run may still be unwinding an approval hook. Do
            // not publish a question that the next turn could answer.
            return self
                .runtime()?
                .send(&json!({
                    "type":"extension_ui_response","id":frame["id"],"cancelled":true
                }))
                .await;
        }
        let resumed = {
            let mut state = self.state.lock().unwrap();
            if frame["type"] == "subagent_lifecycle"
                && matches!(
                    frame["payload"]["status"].as_str(),
                    Some("started" | "running")
                )
                && let Some(id) = frame["payload"]["id"].as_str()
            {
                let owner = frame["payload"]["parentToolCallId"]
                    .as_str()
                    .unwrap_or_default();
                let stopped_call = state.stopped_task_calls.contains(owner)
                    || (state.operator_stopped
                        && state
                            .stopping
                            .as_ref()
                            .is_some_and(|stop| stop.calls.contains(owner)));
                let unclaimed = state.operator_stopped
                    && (owner.is_empty() || state.stopped_task_calls.is_empty())
                    && state
                        .mapper
                        .omp_owner(id)
                        .is_none_or(|prior| prior == owner);
                if stopped_call || unclaimed {
                    // A late registration can cross a prompt boundary. Recheck
                    // this identity only; never sweep the new prompt's roster.
                    let schedule = state.late_children.owners.is_empty();
                    state.late_children.register(id, owner, &frame["payload"]);
                    if schedule {
                        tokio::spawn(
                            self.clone()
                                .stop_late_wake(generation, OmpStopScope::LateWorker),
                        );
                    }
                    return Ok(());
                }
            }
            if matches!(
                frame["type"].as_str(),
                Some("subagent_progress" | "subagent_event")
            ) {
                let source = frame["payload"]["parentToolCallId"].as_str();
                if source.is_some_and(|owner| state.stopped_task_calls.contains(owner))
                    || (state.operator_stopped && source.is_none())
                {
                    return Ok(());
                }
            }
            if state.operator_stopped {
                if frame["type"] == "agent_start" {
                    // Never wait for another ordered receipt on the frame reader.
                    tokio::spawn(
                        self.clone()
                            .stop_late_wake(generation, OmpStopScope::Session),
                    );
                    return Ok(());
                }
                if frame["type"] == "queue_update" {
                    return Ok(());
                }
            }
            if frame["type"] == "agent_start" {
                state.live = true;
            } else if self.spec.family == "omp"
                && !state.live
                && !(frame["type"] == "tool_execution_update"
                    && state.mapper.has_background_tool(&frame))
                && matches!(
                    frame["type"].as_str(),
                    Some(
                        "turn_start"
                            | "message_start"
                            | "message_end"
                            | "message_update"
                            | "tool_execution_start"
                            | "tool_execution_update"
                            | "tool_execution_end"
                            | "agent_end"
                    )
                )
            {
                return Ok(());
            }
            if state.settling
                && matches!(frame["type"].as_str(), Some("agent_start" | "turn_start"))
            {
                state.settling = false;
                self.settle_changed.send_replace(());
                self.maintenance_wake.notify_one();
            }
            if frame["type"] == "turn_start" {
                state.prompt_epoch += 1;
            }
            if frame["type"] == "message_end" && frame["message"]["role"] == "user" {
                state.turn_has_user = true;
            }
            // A paused run resumes with a new model loop.
            let resumed = state.awaiting_work
                && matches!(
                    frame["type"].as_str(),
                    Some("agent_start" | "turn_start" | "message_start" | "tool_execution_start")
                );
            if resumed {
                state.awaiting_work = false;
            }
            resumed.then(|| state.active.clone())
        };
        if let Some(turn) = resumed {
            self.emit(self.waiting_event(turn, false)).await?;
        }
        if self.spec.family == "omp" && frame["type"] == "agent_end" {
            if frame["isTerminal"] == false {
                // A model loop paused, not the run. Invalidate any idle
                // deadline from an earlier run in this session stretch.
                let changed = {
                    let mut state = self.state.lock().unwrap();
                    if std::mem::take(&mut state.settling) {
                        self.settle_changed.send_replace(());
                        self.maintenance_wake.notify_one();
                    }
                    let awaiting = frame["awaitingAsyncWork"] == true;
                    (state.awaiting_work != awaiting).then(|| {
                        state.awaiting_work = awaiting;
                        (state.active.clone(), awaiting)
                    })
                };
                if let Some((turn, awaiting)) = changed {
                    self.emit(self.waiting_event(turn, awaiting)).await?;
                }
                return Ok(());
            }
            let (turn, epoch) = {
                let mut state = self.state.lock().unwrap();
                if state.settling && frame["isTerminal"] != true {
                    return Ok(());
                }
                if std::mem::replace(&mut state.settling, true) {
                    self.settle_changed.send_replace(());
                }
                state.settle_epoch += 1;
                (state.active.clone(), state.settle_epoch)
            };
            let changed = self.settle_changed.subscribe();
            tokio::spawn(self.clone().settle(
                self.runtime()?,
                frame,
                generation,
                turn,
                epoch,
                changed,
            ));
            self.maintenance_wake.notify_one();
            return Ok(());
        }
        if frame["type"] == "agent_start" {
            frame["sessionId"] = self.state.lock().unwrap().native["sessionId"].clone();
        }
        if frame["type"] == "available_commands_update"
            && let Some(commands) = frame["commands"].as_array()
        {
            self.record_omp_commands(commands);
            self.schedule_control_refresh(generation, true);
        }
        if frame["type"] == "config_update" && self.spec.family == "omp" {
            self.schedule_control_refresh(generation, false);
        }
        if frame["type"] == "process_exit" {
            let interrupted = {
                let mut state = self.state.lock().unwrap();
                if state.dead {
                    return Ok(());
                }
                state.dead = true;
                state.background_jobs.clear();
                state.omp_compaction = None;
                state.omp_command = None;
                self.settle_changed.send_replace(());
                state.native["isStreaming"] = json!(false);
                state.native["isCompacting"] = json!(false);
                for (_, reply) in state.extension_results.drain() {
                    let _ = reply.send(Err(anyhow!("Provider process exited")));
                }
                state.btw.interrupt(&self.spec.id)
            };
            if let Some(event) = interrupted {
                self.emit(event).await?;
            }
            let router = self.host_tools.lock().unwrap().take();
            if let Some(router) = router {
                tokio::spawn(async move {
                    router.close().await;
                });
            }
        }
        if frame["type"] == "extension_ui_request"
            && frame["method"] == "notify"
            && let Some(message) = frame["message"].as_str()
        {
            if let Some(payload) = message.strip_prefix("PSESS_SUBMITTED_USER_ENTRY ") {
                let value: Value = serde_json::from_str(payload)?;
                let events = {
                    let mut state = self.state.lock().unwrap();
                    state.turn_has_user = true;
                    state.mapper.submitted_user_entry(&value["entry"])
                };
                self.accept_events(events).await?;
                return Ok(());
            }
            for marker in ["PSESS_ENTRY_CAPTURE ", "PSESS_COMMAND_RESULT "] {
                if let Some(payload) = message.strip_prefix(marker) {
                    let value: Value = serde_json::from_str(payload)?;
                    let mut state = self.state.lock().unwrap();
                    if marker == "PSESS_ENTRY_CAPTURE " {
                        state.tree_entries =
                            value["treeEntries"].as_array().cloned().unwrap_or_default();
                        state.context_entries = value["contextEntries"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default();
                        let leaf = value
                            .get("leafId")
                            .filter(|leaf| leaf.is_string() || leaf.is_null());
                        state.native_leaf = (value["persisted"] == true)
                            .then(|| value["sessionFile"].as_str().map(str::to_owned))
                            .flatten()
                            .zip(leaf.cloned());
                    }
                    if let Some(id) = value["requestId"].as_str()
                        && let Some(reply) = state.extension_results.remove(id)
                    {
                        let result = if value["ok"] == false {
                            Err(anyhow!(
                                "{}",
                                value["error"]
                                    .as_str()
                                    .unwrap_or("Pi extension command failed")
                            ))
                        } else {
                            Ok(value.clone())
                        };
                        let _ = reply.send(result);
                    }
                    return Ok(());
                }
            }
        }
        if self.spec.family == "pi"
            && self.manual_compaction.load(Ordering::Acquire)
            && matches!(
                frame["type"].as_str(),
                Some("compaction_start" | "compaction_end")
            )
        {
            let started = frame["type"] == "compaction_start";
            self.compaction_started.store(started, Ordering::Release);
            if !started {
                self.manual_compaction.store(false, Ordering::Release);
            }
            self.emit(json!({"type":"timeline","provider":self.spec.id,"item":{"type":"compaction","status":if started{"loading"}else{"completed"},"trigger":if frame["reason"]=="manual"{"manual"}else{"auto"}}})).await?;
            return Ok(());
        }
        let (events, responses, children) = {
            let mut state = self.state.lock().unwrap();
            let kind = frame["type"].as_str().unwrap_or_default();
            let may_start_poll = matches!(
                (self.spec.family.as_str(), kind),
                ("pi", "tool_execution_end") | ("omp", "subagent_lifecycle" | "subagent_progress")
            ) && !state.mapper.has_pending_poll();
            let events = state.mapper.map(&frame);
            if kind == "thinking_level_changed"
                && self.spec.family == "omp"
                && let Some(change) = events.first()
            {
                state.config["thinkingOptionId"] = change["thinkingOptionId"].clone();
            }
            if may_start_poll && state.mapper.has_pending_poll() {
                self.maintenance_wake.notify_one();
            }
            if self.spec.family == "omp"
                && (kind == "subagent_lifecycle"
                    && matches!(
                        frame["payload"]["status"].as_str(),
                        Some("started" | "running")
                    )
                    || kind == "tool_execution_end"
                        && events.iter().any(|event| {
                            event["type"] == "provider_subagent"
                                && event["event"]["status"] == "running"
                        }))
            {
                state.omp_child_start_epoch = state.omp_child_start_epoch.wrapping_add(1);
                self.maintenance_wake.notify_one();
            }
            if self.login_active.load(Ordering::Acquire)
                && frame["type"] == "extension_ui_request"
                && frame["method"] == "input"
            {
                for event in &events {
                    if event["type"] == "permission_requested"
                        && let Some(id) = event["request"]["id"].as_str()
                    {
                        state.login_responses.insert(id.to_owned());
                    }
                }
            }
            (
                events,
                state.mapper.drain_responses(),
                state.mapper.drain_child_sessions(),
            )
        };
        for response in responses {
            self.runtime()?.send(&response).await?;
        }
        for child in children {
            self.follow_child(child, generation);
        }
        let completed = events
            .iter()
            .find(|e| e["type"] == "turn_completed")
            .and_then(|e| e["turnId"].as_str())
            .map(str::to_owned);
        self.accept_events(events).await?;
        if completed.is_some() {
            let inner = self.clone();
            tokio::spawn(async move {
                inner.poll_usage(completed).await;
            });
        }
        Ok(())
    }
    fn follow_child(self: &Arc<Self>, child: Value, generation: u64) {
        let (Some(id), Some(file)) = (child["id"].as_str(), child["file"].as_str()) else {
            return;
        };
        let key = format!("{generation}:{id}:{file}");
        if !self.state.lock().unwrap().followed_children.insert(key) {
            return;
        }
        let (id, file) = (id.to_owned(), file.to_owned());
        let status_key = (generation, id.clone());
        let mut status = self.child_status.subscribe();
        let cwd = self.state.lock().unwrap().config["cwd"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let weak = Arc::downgrade(self);
        // Identified as the opened child's file replay identifies the same records.
        let mut mapper = Mapper::new("pi", &self.spec.id).native_ids();
        tokio::spawn(async move {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            // Subscribe before the first read so a final append racing that read
            // cannot be lost. The shared observer also handles atomic replacement.
            let mut observation = match inner
                .child_files
                .subscribe(cwd, file.clone(), inner.context.home.clone())
                .await
            {
                Ok(observation) => Some(observation),
                Err(error) => {
                    tracing::warn!(%error, %file, "Child transcript observation failed");
                    None
                }
            };
            drop(inner);
            let mut offset = 0u64;
            let mut pending = Vec::<u8>::new();
            let mut items = 0usize;
            const MAX_BYTES: u64 = 2 * 1024 * 1024;
            loop {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if inner.closed.load(Ordering::Acquire)
                    || inner.generation.load(Ordering::Acquire) != generation
                    || offset >= MAX_BYTES
                    || items >= 200
                {
                    return;
                }
                // Mark the descriptor seen before reading: terminal notification
                // during this read stays armed and forces another read to EOF.
                let terminal = status
                    .borrow_and_update()
                    .get(&status_key)
                    .copied()
                    .unwrap_or(false);
                if let Ok(mut handle) = tokio::fs::File::open(&file).await
                    && handle.seek(std::io::SeekFrom::Start(offset)).await.is_ok()
                {
                    let start = pending.len();
                    let result = (&mut handle)
                        .take(MAX_BYTES - offset)
                        .read_to_end(&mut pending)
                        .await;
                    offset += (pending.len() - start) as u64;
                    if result.is_ok() {
                        if terminal && !pending.is_empty() && !pending.ends_with(b"\n") {
                            pending.push(b'\n');
                        }
                        if let Some(last) = pending.iter().rposition(|b| *b == b'\n') {
                            for line in pending[..last].split(|b| *b == b'\n') {
                                let Ok(entry) = serde_json::from_slice::<Value>(line) else {
                                    continue;
                                };
                                if !entry["message"]["role"].is_string() {
                                    continue;
                                }
                                for event in mapper.replay_message(&entry["message"], None) {
                                    if event["type"] != "timeline" {
                                        continue;
                                    }
                                    let mut child = json!({"type":"timeline","id":id,"item":history::limit_child_item(event["item"].clone())});
                                    if let Some(timestamp) = entry.get("timestamp") {
                                        child["timestamp"] = timestamp.clone();
                                    }
                                    if inner.emit(json!({"type":"provider_subagent","provider":inner.spec.id,"event":child})).await.is_err(){return;}
                                    items += 1;
                                    if items >= 200 {
                                        return;
                                    }
                                }
                            }
                            pending.drain(..=last);
                        }
                        if terminal {
                            return;
                        }
                    }
                }
                let cancel = inner.context.cancel.clone();
                drop(inner);
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    changed = status.changed() => { if changed.is_err() { return; } },
                    changed = async {
                        match observation.as_mut() {
                            Some(observation) => observation.receiver.changed().await,
                            None => std::future::pending().await,
                        }
                    } => { if changed.is_err() { observation = None; } },
                    _ = tokio::time::sleep(Duration::from_secs(5)), if observation.is_none() && !terminal => {},
                }
            }
        });
    }
    /// Consumes one runtime generation until its terminal frame. A failed frame
    /// must not stop the loop: the process_exit after a transport failure is what
    /// marks this session dead and reports the ended owner to the manager.
    fn attach(self: &Arc<Self>, mut receiver: mpsc::Receiver<Value>, generation: u64) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut terminal = false;
            let mut failed = false;
            while let Some(frame) = receiver.recv().await {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                terminal |= frame["type"] == "process_exit";
                if let Err(error) = inner.frame(frame, generation).await {
                    if failed {
                        tracing::debug!(%error, "Provider event delivery failed");
                    } else {
                        tracing::warn!(%error, "Provider event delivery failed");
                    }
                    failed = true;
                }
            }
            // The queue always ends with process_exit; an end without one (a
            // lost delivery task) still ends this generation instead of leaving
            // a live-looking session with no runtime output.
            if !terminal && let Some(inner) = weak.upgrade() {
                let frame = json!({"type":"process_exit","error":"Provider event stream ended without a process exit"});
                if let Err(error) = inner.frame(frame, generation).await {
                    tracing::warn!(%error, "Provider stream end delivery failed");
                }
            }
        });
    }
    async fn stop_late_wake(self: Arc<Self>, generation: u64, scope: OmpStopScope) {
        let _gate = self.operation.lock().await;
        if self.generation.load(Ordering::Acquire) != generation
            || self.closed.load(Ordering::Acquire)
        {
            return;
        }
        let Ok(runtime) = self.runtime() else { return };
        let stop = async {
            if scope == OmpStopScope::LateWorker {
                let target = {
                    let mut state = self.state.lock().unwrap();
                    let mut target = std::mem::take(&mut state.late_children);
                    if !state.operator_stopped {
                        target
                            .owners
                            .retain(|_, owner| state.stopped_task_calls.contains(owner));
                    }
                    target
                };
                self.cancel_omp_children(&runtime, target, scope).await
            } else {
                if !self.state.lock().unwrap().operator_stopped {
                    return Ok(());
                }
                self.abort_omp_loop(&runtime).await.map(|_| ())
            }
        };
        let result = tokio::time::timeout(OMP_CANCEL_TIMEOUT, stop)
            .await
            .context("OMP late cancellation timed out")
            .and_then(|result| result);
        if let Err(error) = result
            && let Err(report) = self
                .warn(format!("OMP could not stop a late continuation: {error}"))
                .await
        {
            tracing::warn!(%error, %report, "Failed to report a late OMP cancellation");
        }
    }

    async fn abort_omp_loop(&self, runtime: &Transport) -> Result<Value> {
        // 19.5's session.abort() also calls abortBash(). There is no RPC
        // option to spare a concurrent, independently requested /bash.
        ensure!(
            !self.bash_active.load(Ordering::Acquire),
            "OMP cannot interrupt this turn without stopping the running /bash command. Wait for it to finish or use /bash-stop first."
        );
        runtime
            .stop_work(json!({"type":"abort_and_restore_queue"}))
            .await
    }

    async fn native_omp_children(&self, runtime: &Transport) -> Result<OmpChildren> {
        let mut children = OmpChildren::default();
        let roster = runtime.request(json!({"type":"get_subagents"})).await?;
        for child in roster["subagents"]
            .as_array()
            .context("Missing OMP subagent roster")?
        {
            if !matches!(child["status"].as_str(), Some("pending" | "running")) {
                continue;
            }
            let id = child["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .context("Missing OMP subagent id")?;
            let owner = child["parentToolCallId"].as_str().unwrap_or_default();
            children.register(id, owner, child);
        }
        // Jobs can wait for a worker without appearing in get_subagents.
        let bridge = self.state.lock().unwrap().account_command_available;
        if bridge && let Some(command) = self.account_command() {
            let mut reply = self
                .extension(&command, json!({"taskSnapshot":true}))
                .await?;
            let jobs: Vec<(String, String)> = serde_json::from_value(reply["result"].take())?;
            if !jobs.is_empty() {
                children.task_jobs = Some(OmpTaskJobs {
                    command,
                    entries: jobs,
                });
            }
        }
        Ok(children)
    }

    async fn capture_omp_children(&self, runtime: &Transport) -> Result<OmpChildren> {
        let mut children = self.native_omp_children(runtime).await?;
        if let Some(jobs) = &children.task_jobs {
            for (id, _) in &jobs.entries {
                children.owners.entry(id.clone()).or_default();
            }
        }
        children.observe_mapper(&self.state.lock().unwrap().mapper);
        Ok(children)
    }

    async fn cancel_omp_jobs(
        &self,
        jobs: OmpTaskJobs,
        requested: &mut HashSet<String>,
        errors: &mut Vec<String>,
    ) {
        let mut keys = Vec::with_capacity(jobs.entries.len());
        for (id, key) in jobs.entries {
            requested.insert(id);
            keys.push(key);
        }
        // The extension compares (job id, type, start time) immediately
        // before cancelling. A recycled job id is not a cancellation target.
        match self
            .extension(&jobs.command, json!({"cancelTasks":keys}))
            .await
        {
            Ok(reply) if reply["result"] == true => {}
            Ok(_) => errors.push("missing task cancellation acknowledgement".to_owned()),
            Err(error) => errors.push(error.to_string()),
        }
    }

    async fn cancel_omp_children(
        &self,
        runtime: &Transport,
        mut children: OmpChildren,
        scope: OmpStopScope,
    ) -> Result<()> {
        if scope == OmpStopScope::LateWorker
            && children.owners.is_empty()
            && children.calls.is_empty()
        {
            return Ok(());
        }
        if scope == OmpStopScope::Session {
            children.remember_calls();
            self.state
                .lock()
                .unwrap()
                .stopped_task_calls
                .extend(children.calls.iter().cloned());
        }
        let mut errors = Vec::new();
        let mut pending = HashMap::new();
        let mut attempted = HashSet::new();
        let mut stopped_jobs = HashSet::new();
        if let Some(jobs) = children.task_jobs.take() {
            self.cancel_omp_jobs(jobs, &mut stopped_jobs, &mut errors)
                .await;
        }
        // Refresh after canceling jobs and each batch that made progress.
        // OMP's id-only cancel_subagent must never be retried against a
        // replacement, even when it has not sent a lifecycle frame.
        loop {
            let mut live = self.native_omp_children(runtime).await?;
            {
                let state = self.state.lock().unwrap();
                for (id, owner) in &mut live.owners {
                    if owner.is_empty()
                        && let Some(mapped) = state.mapper.omp_owner(id)
                    {
                        mapped.clone_into(owner);
                    }
                }
            }
            if let Some(mut jobs) = live.task_jobs {
                jobs.entries.retain(|(id, _)| {
                    if stopped_jobs.contains(id) {
                        return false;
                    }
                    match live.owners.get(id) {
                        Some(owner) => children.includes(id, owner, live.files.get(id), scope),
                        None => scope == OmpStopScope::Session && !children.owners.contains_key(id),
                    }
                });
                if !jobs.entries.is_empty() {
                    self.cancel_omp_jobs(jobs, &mut stopped_jobs, &mut errors)
                        .await;
                    // Revalidate id-only commands after the task job stops.
                    continue;
                }
            }
            live.owners.retain(|id, owner| {
                children.includes(id, owner, live.files.get(id), scope)
                    && attempted.insert(id.clone())
            });
            if live.owners.is_empty() {
                break;
            }
            self.cancel_omp_batch(runtime, live.owners, &mut pending, &mut errors)
                .await?;
            if scope == OmpStopScope::LateWorker || !runtime.is_running() {
                break;
            }
        }
        for (id, owner) in children.owners {
            if !attempted.contains(&id) {
                self.record_omp_interruption(&id, &owner).await?;
            }
        }
        if !pending.is_empty() {
            // cancelAsyncJob can win the race with cancel_subagent. The latter
            // then returns false before OMP publishes 'aborted' and removes
            // the child. Share one settling window across the captured group.
            let mut active = omp_subagent_roster(runtime, Some(&pending)).await;
            if let Some(ids) = &active
                && pending.keys().any(|id| ids.contains(id))
            {
                let mut status = self.child_status.subscribe();
                let generation = self.generation.load(Ordering::Acquire);
                let deadline = Instant::now() + Duration::from_millis(500);
                for id in pending.keys() {
                    if !ids.contains(id) {
                        continue;
                    }
                    let key = (generation, id.clone());
                    let terminal = status.wait_for(|rows| rows.get(&key) == Some(&true));
                    if tokio::time::timeout_at(deadline, terminal).await.is_err() {
                        break;
                    }
                }
                // A timeout or a stale terminal event is not proof of cancellation.
                active = omp_subagent_roster(runtime, Some(&pending)).await;
            }
            for (id, owner) in pending {
                if active.as_ref().is_some_and(|ids| !ids.contains(&id)) {
                    self.record_omp_interruption(&id, &owner).await?;
                } else {
                    errors.push(format!("{id}: cancellation was not confirmed"));
                }
            }
        }
        ensure!(
            errors.is_empty(),
            "OMP could not stop subagents: {}",
            errors.join("; ")
        );
        Ok(())
    }

    async fn cancel_omp_batch(
        &self,
        runtime: &Transport,
        batch: HashMap<String, String>,
        pending: &mut HashMap<String, String>,
        errors: &mut Vec<String>,
    ) -> Result<()> {
        for (id, owner) in batch {
            {
                let mut state = self.state.lock().unwrap();
                if state.mapper.omp_owner(&id).is_some_and(|now| now != owner) {
                    continue;
                }
                // A registration observed by this sweep doesn't also need
                // a second, queued cancellation after the operation gate.
                if state.late_children.owners.get(&id) == Some(&owner) {
                    state.late_children.owners.remove(&id);
                    state.late_children.files.remove(&id);
                }
            }
            // OMP 19.5 validates ownership against this session's roster,
            // tombstones the live ref and disposes its nested sessions.
            let result = runtime
                .stop_work(json!({"type":"cancel_subagent","subagentId":id}))
                .await;
            match result {
                Ok(_) if !runtime.is_running() => return Ok(()),
                Ok(reply) if reply["cancelled"] == true => {
                    self.record_omp_interruption(&id, &owner).await?;
                }
                Ok(reply) if reply["cancelled"] == false => {
                    pending.insert(id, owner);
                }
                Ok(_) => errors.push(format!("{id}: cancellation was not confirmed")),
                Err(error) => errors.push(format!("{id}: {error}")),
            }
        }
        Ok(())
    }

    async fn record_omp_interruption(&self, id: &str, owner: &str) -> Result<()> {
        let _frames = self.frame_gate.lock().await;
        let events = self
            .state
            .lock()
            .unwrap()
            .mapper
            .interrupt_omp_child(id, owner);
        self.accept_events(events).await
    }

    async fn extension(&self, name: &str, mut payload: Value) -> Result<Value> {
        let id = uuid::Uuid::new_v4().to_string();
        payload["requestId"] = json!(id);
        let (send, receive) = oneshot::channel();
        self.state
            .lock()
            .unwrap()
            .extension_results
            .insert(id.clone(), send);
        let _pending = PendingExtension {
            state: &self.state,
            id: &id,
        };
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload)?);
        self.runtime()?
            .request(json!({"type":"prompt","message":format!("/{name} {encoded}")}))
            .await?;
        let timeout = self
            .state
            .lock()
            .unwrap()
            .config
            .pointer("/providerOptions/extensionTimeoutMs")
            .and_then(Value::as_u64)
            .unwrap_or(30000);
        tokio::time::timeout(Duration::from_millis(timeout), receive)
            .await
            .map_err(|_| anyhow!("Pi extension result timed out"))?
            .map_err(|_| anyhow!("Pi extension result channel closed"))?
    }
    /// Captures live Pi entries, then returns the native session file's history
    /// only when it provably reconstructs the live conversation.
    async fn pi_file_history(&self) -> Result<Option<history::History>> {
        self.extension("psess_capture_entries", json!({})).await?;
        let (persistent, captured) = {
            let state = self.state.lock().unwrap();
            (
                state.config["internal"] != true && state.config["persistSession"] != false,
                state.native_leaf.clone(),
            )
        };
        let Some((path, leaf)) = captured.filter(|_| persistent) else {
            return Ok(None);
        };
        match history::verified_pi_live(&self.spec.id, Path::new(&path), &leaf).await {
            Ok(history) => Ok(history),
            Err(error) => {
                // Unverified, not fatal: callers fall back or refuse to mutate.
                tracing::warn!(%error, "Pi native session file could not verify live history");
                Ok(None)
            }
        }
    }
    async fn register_omp_tools(
        &self,
        runtime: &Arc<Transport>,
        config: &Value,
    ) -> Result<Arc<Router>> {
        let cwd = config["cwd"].as_str().context("OMP requires cwd")?;
        let env = launch::external_env(&self.spec, &self.context);
        // MCP connections and catalog preparation do not depend on the
        // event filter. Finish both before admission and own either cleanup.
        let (updates, router) = tokio::join!(
            configure_message_updates(runtime),
            Router::register(
                runtime.clone(),
                &self.context,
                Path::new(cwd),
                &env,
                &self.spec.command,
                config,
            )
        );
        if let Err(error) = updates {
            if let Ok(router) = router {
                router.close().await;
            }
            return Err(error);
        }
        router
    }

    async fn start_mode_runtime(
        &self,
        config: &Value,
        path: Option<&str>,
        previous: &Value,
    ) -> Result<ModeRuntime> {
        let mut command = launch::command(
            &self.spec,
            config,
            &self.context,
            path.map(|path| launch::Source::Resume(path, None)),
            self.assets.lock().unwrap().as_ref(),
        )?;
        if let Some(name) = &self.catalog_command {
            command
                .env
                .insert(launch::CATALOG_COMMAND_ENV.into(), name.clone());
        }
        let (next, mut receiver) = Transport::spawn_session(
            command,
            launch::timeout(&self.spec, config),
            self.context.cancel.child_token(),
            self.account_command(),
        )
        .await?;
        // Discard the new process's transcript replay, but retain its keyed
        // startup chrome for the generation handoff.
        let done = CancellationToken::new();
        let drain_done = done.clone();
        let command = self.account_command();
        let drain = tokio::spawn(async move {
            let mut ui = Value::Null;
            let mut jobs = JobInventory::default();
            loop {
                let frame = tokio::select! {
                    biased;
                    _ = drain_done.cancelled() => break,
                    frame = receiver.recv() => frame,
                };
                let Some(frame) = frame else { break };
                if let Some(snapshot) = background_jobs(&frame, command.as_deref()) {
                    jobs = snapshot;
                } else if frame["type"] == "extension_ui_request"
                    && let Some(patch) = super::extension_ui::patch(&frame)
                {
                    super::extension_ui::apply(&mut ui, patch);
                }
            }
            (receiver, ui, jobs)
        });
        let initialized = async {
            let timeout = if path.is_some() {
                launch::resume_timeout(&self.spec, config)
            } else {
                launch::ready_timeout(&self.spec, config)
            };
            next.negotiate(timeout).await?;
            let resume = if let Some(file) = path {
                Some(OmpResume {
                    file,
                    draft: false,
                    session_id: previous["sessionId"]
                        .as_str()
                        .context("Missing OMP session id during approval mode change")?
                        .into(),
                    model: None,
                })
            } else {
                None
            };
            let (state, notice) =
                initialized_state(&next, config, path.is_some(), true, resume.as_ref()).await?;
            let router = self.register_omp_tools(&next, config).await?;
            Ok::<_, anyhow::Error>((state, notice, router))
        }
        .await;
        done.cancel();
        let (receiver, ui, jobs) = match drain.await {
            Ok(receiver) => receiver,
            Err(error) => {
                next.close().await.ok();
                return Err(error.into());
            }
        };
        let (state, notice, router) = match initialized {
            Ok(value) => value,
            Err(error) => {
                next.close().await.ok();
                return Err(error);
            }
        };
        Ok(ModeRuntime {
            runtime: next,
            receiver,
            state,
            ui,
            jobs,
            notice,
            router,
        })
    }

    async fn restart(self: &Arc<Self>, mode: &str) -> Result<()> {
        // Fence the old process_exit until a replacement is attached. If both
        // launches fail it still reaches the manager and ends the dead owner.
        let frames = self.frame_gate.lock().await;
        let native = self.refresh().await?;
        let (mut config, previous_mode) = {
            let state = self.state.lock().unwrap();
            ensure!(
                runtime_unload_readiness(&native, state.busy(), false) != UnloadReadiness::Busy,
                "Wait for OMP to finish pending work before changing approval mode"
            );
            (state.config.clone(), state.mode.clone())
        };
        let mut path = native["sessionFile"].as_str();
        if config["internal"] == true || config["persistSession"] == false {
            path = None;
        } else if let Some(file) = path
            && !tokio::fs::try_exists(file).await?
        {
            // An empty new OMP session may have a name but no journal yet.
            path = None;
        }
        ensure!(
            path.is_some() || native["messageCount"] == 0,
            "Cannot change approval mode without losing this unsaved OMP conversation"
        );

        // Starting --session while the old writer is alive redirects future
        // resumes to a continuation. Only overlap processes for an empty draft.
        if path.is_some() {
            self.runtime()?.finish_omp().await?;
        }
        config["modeId"] = json!(mode);
        let mut rejected = None;
        let replacement = match self.start_mode_runtime(&config, path, &native).await {
            Err(error) if path.is_some() && !self.closed.load(Ordering::Acquire) => {
                config["modeId"] = json!(previous_mode);
                let restored = self.start_mode_runtime(&config, path, &native).await.map_err(
                    |restore| anyhow!("OMP mode change failed: {error}; could not restore the previous mode: {restore}"),
                )?;
                rejected = Some(error);
                restored
            }
            result => result?,
        };
        let ModeRuntime {
            runtime: next,
            receiver,
            state,
            ui,
            jobs,
            notice,
            router,
        } = replacement;
        if self.closed.load(Ordering::Acquire) {
            router.close().await;
            next.close().await.ok();
            bail!("OMP session is closed");
        }
        let session_id = state["sessionId"].clone();
        let identities = router.identities();
        let unavailable = router.unavailable_servers().to_vec();
        let old_tools = self.host_tools.lock().unwrap().replace(router);
        let previous = self.runtime.lock().unwrap().replace(next.clone());
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.child_status.send_modify(|statuses| statuses.clear());
        let jobs_changed;
        let ended_children = {
            let mut data = self.state.lock().unwrap();
            let ended_children = data.mapper.close_work();
            jobs_changed = data.background_jobs != jobs.running;
            data.background_jobs = jobs.running;
            data.mode = config["modeId"].as_str().map(str::to_owned);
            data.config = config;
            data.native = state;
            data.resumed_file = path.map(str::to_owned);
            data.commands = None;
            data.account = None;
            data.usage_analytics = None;
            data.controls = Default::default();
            data.account_command_available = false;
            data.initializing_omp = true;
            data.pending_account = None;
            data.catalog_command_available = false;
            data.auto_retry = None;
            data.refresh_after_prompt = false;
            data.shown_queue = None;
            data.login_responses.clear();
            data.update_features();
            data.dead = false;
            data.prompt_epoch += 1;
            data.live = false;
            data.operator_stopped = false;
            data.stopped_task_calls.clear();
            data.late_children = OmpChildren::default();
            data.settling = false;
            self.settle_changed.send_replace(());
            self.maintenance_wake.notify_one();
            data.bridged_tools = identities.clone();
            data.mapper.set_bridged_tools(&identities);
            ended_children
        };
        if let Some(old_tools) = old_tools {
            old_tools.close().await;
        }
        if let Some(previous) = previous {
            previous.close().await.ok();
        }
        self.emit(super::extension_ui::replace(ui)).await?;
        self.publish_job_history(jobs.recent).await?;
        if jobs_changed {
            self.emit(json!({"type":"provider_tasks_changed","provider":self.spec.id}))
                .await?;
        }
        self.accept_events(ended_children).await?;
        if let Some(notice) = notice {
            self.warn(notice).await?;
        }
        for message in unavailable {
            self.warn(message).await?;
        }
        drop(frames);
        self.attach(receiver, generation);
        subscribe(&next).await;
        self.install_omp_bridge(&next, generation);
        if session_id != native["sessionId"] {
            self.emit(
                json!({"type":"thread_started","provider":self.spec.id,"sessionId":session_id}),
            )
            .await?;
        }
        if let Some(error) = rejected {
            return Err(error.context("OMP kept the previous approval mode"));
        }
        Ok(())
    }
}
fn runtime_unload_readiness(
    native: &Value,
    adapter_busy: bool,
    resumable: bool,
) -> UnloadReadiness {
    // OMP reopens outside plan mode. Dropping this runtime between prompts
    // would silently turn a planning task into an execution task.
    if adapter_busy
        || native["planModeEnabled"] == true
        || native["isStreaming"].as_bool() == Some(true)
        || native["isCompacting"].as_bool() == Some(true)
        || native["queuedMessageCount"]
            .as_u64()
            .is_some_and(|count| count > 0)
        || native["hasPendingAsyncWork"].as_bool() == Some(true)
        || native["isSettled"].as_bool() == Some(false)
    {
        UnloadReadiness::Busy
    } else if resumable
        && native["isStreaming"].as_bool() == Some(false)
        && native["isCompacting"].as_bool() == Some(false)
        && native["queuedMessageCount"].as_u64() == Some(0)
        && native["hasPendingAsyncWork"].as_bool() == Some(false)
        && native["isSettled"].as_bool() == Some(true)
    {
        UnloadReadiness::Ready
    } else {
        UnloadReadiness::Unknown
    }
}

/// The acknowledgement, not a successful command alone, proves delta support.
fn delta_updates_supported(result: Result<Value>) -> Result<bool> {
    match result {
        Ok(data) if data["messageUpdates"] == "delta" => Ok(true),
        // COMPAT(ompMessageUpdates): added in v0.13.22, remove after 2027-05-14 once the OMP floor echoes messageUpdates.
        Ok(data) if data.get("messageUpdates").is_none() || data["messageUpdates"] == "full" => {
            Ok(false)
        }
        Ok(data) => bail!(
            "OMP returned an invalid messageUpdates acknowledgement: {}",
            data["messageUpdates"]
        ),
        Err(error) => {
            if error.downcast_ref::<CommandError>().is_some_and(|command| {
                let text = command.0.to_ascii_lowercase();
                text.contains("set_event_filter")
                    && (text.contains("unknown command")
                        || text.contains("not supported")
                        || text.contains("unrecognized"))
            }) {
                Ok(false)
            } else {
                Err(error)
            }
        }
    }
}

async fn configure_message_updates(runtime: &Transport) -> Result<()> {
    let supported = delta_updates_supported(
        runtime
            .request(json!({"type":"set_event_filter","events":null,"messageUpdates":"delta"}))
            .await,
    )?;
    if supported {
        tracing::debug!("OMP RPC delta message updates enabled");
    } else {
        tracing::warn!(
            "OMP does not support delta message updates; retaining full snapshots. Update OMP to enable delta delivery"
        );
    }
    Ok(())
}

async fn subscribe(runtime: &Transport) {
    if !runtime.use_child_messages()
        && runtime
            .request(json!({"type":"set_subagent_subscription","level":"events"}))
            .await
            .is_ok()
    {
        return;
    }
    if let Err(error) = runtime
        .request(json!({"type":"set_subagent_subscription","level":"progress"}))
        .await
    {
        tracing::debug!(%error,"OMP subagent subscriptions unavailable");
    }
}

async fn omp_subagent_roster(
    runtime: &Transport,
    captured: Option<&HashMap<String, String>>,
) -> Option<Vec<String>> {
    let (_, roster) = runtime
        .request_with_timeout(
            json!({"type":"get_subagents"}),
            Some(Duration::from_secs(2)),
        )
        .await
        .ok()?;
    roster["subagents"]
        .as_array()?
        .iter()
        .filter(|child| super::events::omp_task_status(child, false) == "running")
        .filter(|child| {
            // A live name alone doesn't prove that the stopped run survived.
            let prior = child["id"].as_str().and_then(|id| captured?.get(id));
            !prior
                .zip(child["parentToolCallId"].as_str())
                .is_some_and(|(old, current)| {
                    !old.is_empty() && !current.is_empty() && old != current
                })
        })
        .map(|child| {
            child["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        })
        .collect()
}

struct ExplicitModel<'a> {
    selector: &'a str,
    provider: &'a str,
    model_id: &'a str,
}

struct OmpResume<'a> {
    file: &'a str,
    draft: bool,
    session_id: String,
    model: Option<ExplicitModel<'a>>,
}

fn verify_omp_selection(state: &Value, config: &Value) -> Result<()> {
    if let Some(selector) = config["model"].as_str().filter(|id| !id.starts_with('@'))
        && let Some((provider, model)) = selector.split_once('/')
    {
        ensure!(
            state["model"]["provider"] == provider && state["model"]["id"] == model,
            "OMP did not select the exact requested model {selector}. Review the model before starting."
        );
    }
    Ok(())
}

impl OmpResume<'_> {
    fn verify(&self, state: &Value) -> Result<()> {
        let file = state["sessionFile"].as_str().map(Path::new);
        if self.draft {
            // OMP reserves a new timestamped path until the first message.
            // Never attach to an existing conversation found by --session-id.
            ensure!(
                state["sessionId"] == self.session_id
                    && state["messageCount"] == 0
                    && file.is_some_and(|p| p.parent() == Path::new(self.file).parent()),
                "OMP_HISTORY_UNAVAILABLE: OMP did not reopen the same empty draft in its original directory."
            );
        } else {
            ensure!(
                state["sessionId"] == self.session_id && file == Some(Path::new(self.file)),
                "OMP did not reopen the original session file and id; refused to resume a different session"
            );
        }
        if let Some(model) = &self.model {
            ensure!(
                state["model"]["provider"] == model.provider
                    && state["model"]["id"] == model.model_id,
                "OMP did not select the exact requested model {}. Select an available model to continue this same session.",
                model.selector,
            );
        }
        Ok(())
    }
}

/// The runtime's state, plus a user-facing notice when the session's saved
/// model could not be restored and OMP kept a different one.
async fn initialized_state(
    runtime: &Transport,
    config: &Value,
    resume: bool,
    omp: bool,
    omp_resume: Option<&OmpResume<'_>>,
) -> Result<(Value, Option<String>)> {
    let mut notice = None;
    // A leased journal can redirect --session to a continuation. Never
    // restore settings on that other conversation or publish it as our own.
    let read_state = async || -> Result<Value> {
        let state = runtime.request(json!({"type":"get_state"})).await?;
        if let Some(expected) = omp_resume {
            expected.verify(&state)?;
        }
        Ok(state)
    };
    let mut state = read_state().await?;
    if omp && !resume {
        verify_omp_selection(&state, config)?;
        if let Some(requested) = config["thinkingOptionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            && let Some(levels) = state["thinkingLevels"].as_array()
        {
            ensure!(
                levels.iter().any(|level| level == requested)
                    && thinking_selector(&state) == requested,
                "OMP did not select the requested thinking level. Refresh the model list and choose a supported level."
            );
        }
    }
    if let Some(model) = omp_resume.and_then(|resume| resume.model.as_ref()) {
        // --model bypasses restoration but does not record a model_change on an
        // existing branch. The exact-match RPC records it even for the active model.
        runtime
            .request(json!({
                "type":"set_model","provider":model.provider,"modelId":model.model_id,
            }))
            .await?;
        state = read_state().await?;
    } else if resume
        && let Some((provider, id)) = config["model"]
            .as_str()
            .and_then(|model| model.split_once('/').or_else(|| model.split_once(':')))
            .filter(|(p, i)| !p.is_empty() && !i.is_empty())
        && (state["model"]["provider"] != provider || state["model"]["id"] != id)
    {
        let models = runtime
            .request(json!({"type":"get_available_models"}))
            .await?;
        if models["models"].as_array().is_some_and(|models| {
            models
                .iter()
                .any(|model| model["provider"] == provider && model["id"] == id)
        }) {
            runtime
                .request(json!({"type":"set_model","provider":provider,"modelId":id}))
                .await?;
            state = read_state().await?;
        } else if !omp {
            let current = catalog::model_id(&state["model"])
                .unwrap_or_else(|| "the provider's default model".into());
            notice = Some(format!(
                "The saved model {provider}/{id} is not available now, so this session continues with {current}."
            ));
        }
        // Some OMP builds reopen with a default even when the saved
        // account disappeared. Treat that like an explicit startup refusal.
        if omp && (state["model"]["provider"] != provider || state["model"]["id"] != id) {
            return Err(super::SavedModelUnavailable {
                detail: format!("Could not restore the saved model {provider}/{id}"),
            }
            .into());
        }
    }
    if omp
        && let Some(enabled) = config["featureValues"]["fast_mode"].as_bool()
        && catalog::can_set_fast(&state, enabled)
        && state["fastModeEnabled"] != enabled
    {
        let result = runtime
            .request(json!({"type":"set_fast_mode","enabled":enabled}))
            .await?;
        state["fastModeEnabled"] = result["enabled"].clone();
        state["fastModeActive"] = result["active"].clone();
    }
    Ok((state, notice))
}
impl Session {
    /// Whether this is `parent`'s session with a runtime that can still publish
    /// live child rows (an OMP `subagent_event` or a followed Pi child file).
    pub(super) fn publishes_for(&self, parent: &str) -> bool {
        if self.inner.closed.load(Ordering::Acquire) || self.inner.runtime.lock().unwrap().is_none()
        {
            return false;
        }
        let state = self.inner.state.lock().unwrap();
        !state.dead && state.native["sessionFile"].as_str() == Some(parent)
    }
    /// The child's file replay, published in this session's live stream behind
    /// every child row already published. Live child rows (OMP `subagent_event`
    /// messages, the Pi child-file tail) and the replay map the same records
    /// with the same native identity, so a held row equal to a snapshot row is
    /// that record again and is dropped once the snapshot is applied.
    pub(super) async fn replay_child(
        &self,
        request: &crate::providers::api::SubagentHistoryRequest,
        read: impl Future<Output = Result<(Vec<Value>, HistoryCoverage)>>,
    ) -> Result<crate::providers::api::SubagentHistory> {
        self.inner
            .holds
            .publish_replay(
                request,
                &self.inner.spec.id,
                &self.inner.sink,
                read,
                |item, snapshot| snapshot.contains(item),
            )
            .await
    }
    pub(super) async fn open(
        spec: ProviderSpec,
        mut config: Value,
        mut context: LaunchContext,
        resume: Option<Resume>,
        options: Value,
        sink: EventSink,
        probes: &launch::CommandProbes,
    ) -> Result<Arc<Self>> {
        launch::validate_options(&spec.family, &config["providerOptions"])?;
        context.cancel = context.cancel.child_token();
        let omp = spec.family == "omp";
        let (persistence, mut snapshot) = match resume {
            Some(resume) => (Some(resume.persistence), resume.snapshot),
            None => (None, None),
        };
        let path = persistence
            .as_ref()
            .and_then(|p| p["nativeHandle"].as_str().or(p["sessionId"].as_str()))
            .map(str::to_owned);
        let history_only = omp && options["purpose"] == "history";
        let mut before = if omp && snapshot.is_none() {
            if let Some(path) = path.as_deref() {
                crate::providers::api::native_file_revision(Path::new(path))
                    .await
                    .map(omp_revision)
            } else {
                None
            }
        } else {
            None
        };
        let draft = if omp
            && !history_only
            && before.is_none()
            && let Some(file) = &path
        {
            match tokio::fs::symlink_metadata(file).await {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    ensure!(
                        options["emptyOmpDraft"] == true,
                        "OMP_HISTORY_UNAVAILABLE: Restore the original OMP session file and retry. Saved messages have been kept."
                    );
                    true
                }
                Err(error) => return Err(error.into()),
                Ok(_) => false,
            }
        } else {
            false
        };
        if omp && persistence.is_none() && config["model"].as_str().is_none_or(str::is_empty) {
            let policy = crate::agent::profiles::Policy::for_launch(&context, &spec, true)?;
            if let Some(model) = launch::fresh_model(&config, policy.as_ref()) {
                config["model"] = json!(model);
            }
        }
        let checkpoint_matches = !history_only
            && before
                .as_ref()
                .is_some_and(|revision| options["historyCheckpoint"] == *revision);
        let eval_images = history::eval_images(&spec, &context, &config, path.as_deref());
        let mut loaded = None;
        if let Some(file) = path.as_deref().filter(|_| !checkpoint_matches && !draft) {
            if omp {
                if snapshot.is_none() {
                    snapshot = history::OmpSnapshot::open(Path::new(file)).await?;
                }
                if let Some(snapshot) = &mut snapshot {
                    snapshot.bridged_tools =
                        persistence.as_ref().unwrap()["metadata"]["bridgedTools"].clone();
                }
            } else {
                let history = history::load_with_metadata(
                    &spec.family,
                    &spec.id,
                    Path::new(file),
                    None,
                    &persistence.as_ref().unwrap()["metadata"],
                    eval_images.as_ref(),
                )
                .await?;
                loaded = Some(InitialHistory::Pi(history));
            }
        }
        let history_descriptor = if history_only {
            let file = path
                .as_deref()
                .context("OMP history session file is unavailable")?;
            let descriptor = snapshot.as_ref().map_or(&Value::Null, |h| &h.descriptor);
            if let Some(id) = persistence.as_ref().unwrap()["sessionId"].as_str()
                && !id.is_empty()
                && id != file
                && descriptor["sessionId"].is_string()
            {
                ensure!(
                    descriptor["sessionId"] == id,
                    "The saved OMP session file belongs to a different session"
                );
            }
            descriptor
        } else {
            &Value::Null
        };
        // If OMP edited or branched the file while we were offline, launching
        // with the old selector would write it back over the active branch.
        let mut restored_selection = false;
        if omp
            && options["resumeModel"]
                .as_str()
                .is_none_or(|s| s.trim().is_empty())
            && let Some(history) = snapshot.as_ref().filter(|h| h.complete())
        {
            if history.descriptor["modelPreset"].is_string()
                && history.descriptor["model"].is_null()
                && config["model"].is_string()
            {
                // No recorded model: resolve the bound preset in OMP, not a
                // stale cached model from before the session changed branch.
                config["model"] = Value::Null;
                restored_selection = true;
            }
            for key in ["model", "thinkingOptionId"] {
                let selected = &history.descriptor[key];
                if selected.is_string() && config[key] != *selected {
                    config[key] = selected.clone();
                    restored_selection = true;
                }
            }
        }
        // A saved read cannot update the stored launch configuration. If the
        // branch changed offline the first live resume must restore it too.
        if history_only && restored_selection {
            before = None;
        }
        // Only the authenticated manager adds this option. Its value is an intent
        // marker; the adapter must launch the normalized model from config.
        let explicit_model = if omp
            && !history_only
            && !draft
            && let Some(path) = path.as_deref()
            && options["resumeModel"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
        {
            let (selector, (provider, model_id)) = config["model"]
                .as_str()
                .and_then(|s| s.split_once('/').map(|parts| (s, parts)))
                .filter(|(_, (provider, id))| !provider.trim().is_empty() && !id.trim().is_empty())
                .ok_or_else(|| {
                    anyhow!("Select an exact OMP provider/model to continue this same session.")
                })?;
            ensure!(
                config["internal"] != true
                    && config["persistSession"] != false
                    && options["persistSession"] != false
                    && Path::new(path).is_absolute()
                    && tokio::fs::metadata(path)
                        .await
                        .is_ok_and(|meta| meta.is_file()),
                "The original OMP session file is unavailable for model recovery"
            );
            Some(ExplicitModel {
                selector,
                provider,
                model_id,
            })
        } else {
            None
        };
        let omp_resume = if omp
            && !history_only
            && let Some((path, persistence)) = path.as_deref().zip(persistence.as_ref())
        {
            let session_id = if let Some(id) = persistence["sessionId"]
                .as_str()
                .filter(|id| !id.is_empty() && *id != path)
            {
                id.to_owned()
            } else {
                // Imported handles can use the path as sessionId. The native ID
                // comes from that file, not from the runtime being admitted.
                if let Some(history) = &snapshot {
                    history.descriptor["sessionId"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .context("The original OMP session id is unavailable for resume")?
                        .to_owned()
                } else {
                    history::omp_session_id(Path::new(path)).await?
                }
            };
            Some(OmpResume {
                file: path,
                draft,
                session_id,
                model: explicit_model,
            })
        } else {
            None
        };
        let assets = if history_only {
            None
        } else if omp {
            Some(launch::omp_assets(&spec)?)
        } else {
            Some(launch::pi_assets(&spec, &config, &context, probes).await?)
        };
        let supports_mcp = omp || assets.as_ref().is_some_and(|a| a.mcp);
        let launch_command = if history_only {
            None
        } else {
            Some(launch::command(
                &spec,
                &config,
                &context,
                match &omp_resume {
                    Some(resume) if resume.draft => Some(launch::Source::Empty(&resume.session_id)),
                    _ => path.as_deref().map(|path| {
                        launch::Source::Resume(
                            path,
                            omp_resume
                                .as_ref()
                                .and_then(|resume| resume.model.as_ref())
                                .map(|model| model.selector),
                        )
                    }),
                },
                assets.as_ref(),
            )?)
        };
        let native = if history_only {
            let model = history_descriptor["model"]
                .as_str()
                .and_then(|model| model.split_once('/'))
                .map(|(provider, id)| json!({"provider":provider,"id":id}));
            let session_id = history_descriptor
                .get("sessionId")
                .unwrap_or(&persistence.as_ref().unwrap()["sessionId"]);
            let thinking = history_descriptor["thinkingOptionId"]
                .as_str()
                .or_else(|| config["thinkingOptionId"].as_str());
            json!({"sessionId":session_id,"sessionFile":path,"model":model,"thinkingLevel":thinking})
        } else {
            json!({})
        };
        let mode = omp.then(|| launch::omp_mode(&config).to_owned());
        let mut mapper = Mapper::new(&spec.family, &spec.id);
        mapper.eval_images = eval_images.clone();
        let bridged_tools = persistence
            .as_ref()
            .map(|p| p["metadata"]["bridgedTools"].clone())
            .unwrap_or(Value::Null);
        mapper.set_bridged_tools(&bridged_tools);
        mapper.set_cwd(config["cwd"].as_str().unwrap_or(""));
        let usage_env = launch_command.as_ref().map(|command| &command.env);
        let usage_command = usage_env
            .map(|env| launch::command_prefix(&spec, env))
            .unwrap_or_default();
        let usage_env = json!(usage_env);
        let catalog_command =
            (!history_only && omp && spec.options["catalogDiscovery"] == "manual")
                .then(|| format!("psess-catalog-{}", uuid::Uuid::new_v4().simple()));
        let inner = Arc::new(Inner {
            state: Mutex::new(State {
                config: config.clone(),
                native,
                mode,
                active: None,
                mapper,
                tree_entries: vec![],
                context_entries: vec![],
                commands: None,
                extension_results: HashMap::new(),
                omp_compaction: None,
                omp_command: None,
                btw: Default::default(),
                features: Arc::from([]),
                controls: omp_controls::SessionControls::from_history(history_descriptor),
                account: None,
                usage_analytics: None,
                account_command_available: false,
                initializing_omp: omp && !history_only,
                pending_account: None,
                background_jobs: Vec::new(),
                catalog_command_available: false,
                models: None,
                auto_retry: None,
                refresh_after_prompt: false,
                login_responses: HashSet::new(),
                shown_queue: None,
                resumed_file: path
                    .as_ref()
                    .filter(|_| {
                        omp && !history_only
                            && !draft
                            && config["internal"] != true
                            && config["persistSession"] != false
                    })
                    .cloned(),
                dead: false,
                prompt_epoch: 0,
                omp_child_start_epoch: 0,
                turn_has_user: false,
                live: persistence.is_none(),
                operator_stopped: false,
                stopping: None,
                stopped_task_calls: HashSet::new(),
                late_children: OmpChildren::default(),
                settling: false,
                settle_epoch: 0,
                awaiting_work: false,
                bridged_tools,
                followed_children: HashSet::new(),
                acknowledgement: None,
                native_leaf: None,
            }),
            spec,
            context,
            runtime: Mutex::new(None),
            assets: Mutex::new(assets),
            catalog_command,
            host_tools: Mutex::new(None),
            sink,
            holds: Default::default(),
            child_status: watch::channel(HashMap::new()).0,
            child_files: crate::files::observer::Observers::new(),
            closed: AtomicBool::new(false),
            generation: AtomicU64::new(1),
            frame_gate: tokio::sync::Mutex::new(()),
            maintenance_wake: Arc::new(Notify::new()),
            settle_changed: watch::channel(()).0,
            operation: tokio::sync::Mutex::new(()),
            manual_compaction: AtomicBool::new(false),
            compaction_started: AtomicBool::new(false),
            compaction_ends: watch::channel(0).0,
            login_active: AtomicBool::new(false),
            bash_active: AtomicBool::new(false),
            usage_key: uuid::Uuid::new_v4().to_string(),
            usage_env,
            usage_command,
        });
        let mut omp_draft = false;
        if let Some(mut command) = launch_command {
            if let Some(name) = &inner.catalog_command {
                command
                    .env
                    .insert(launch::CATALOG_COMMAND_ENV.into(), name.clone());
            }
            let (runtime, receiver) = Transport::spawn_session(
                command,
                launch::timeout(&inner.spec, &config),
                inner.context.cancel.child_token(),
                inner.account_command(),
            )
            .await?;
            *inner.runtime.lock().unwrap() = Some(runtime.clone());
            // Spool startup output until the resumed file, id and any explicit
            // model override are verified. A different session must publish nothing.
            let deferred = if omp_resume.is_some() {
                Some(receiver)
            } else {
                inner.attach(receiver, 1);
                None
            };
            let initialize = async {
                if omp {
                    let timeout = if omp_resume.is_some() && !draft {
                        launch::resume_timeout(&inner.spec, &config)
                    } else {
                        launch::ready_timeout(&inner.spec, &config)
                    };
                    runtime.negotiate(timeout).await?;
                }
                let (mut native, notice) = initialized_state(
                    &runtime,
                    &config,
                    persistence.is_some() && !draft,
                    omp,
                    omp_resume.as_ref(),
                )
                .await?;
                if omp && options["inheritForkEffort"] == true
                    && let Some(level) = config["thinkingOptionId"].as_str()
                    && thinking_selector(&native) != level
                    && native["thinkingLevels"].as_array().is_some_and(|levels| levels.iter().any(|v| v == level))
                {
                    runtime.request(json!({"type":"set_thinking_level","level":level})).await?;
                    native = runtime.request(json!({"type":"get_state"})).await?;
                    if let Some(expected) = &omp_resume {
                        expected.verify(&native)?;
                    }
                    ensure!(thinking_selector(&native) == level, "OMP did not restore the fork's thinking level");
                }
                // OMP assigns a path at creation but writes the journal only on first use.
                if omp && (draft || persistence.is_none()) && native["messageCount"] == 0
                    && let Some(file) = native["sessionFile"].as_str()
                {
                    omp_draft = tokio::fs::symlink_metadata(file).await
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
                }
                {
                    let mut state = inner.state.lock().unwrap();
                    if let Some(model) = catalog::model_id(&native["model"]) {
                        state.config["model"] = json!(model);
                    }
                    if let Some(level) = thinking_selector(&native).as_str() {
                        state.config["thinkingOptionId"] = json!(level);
                    }
                    state.native = native;
                    state.update_features();
                }
                if let Some(receiver) = deferred {
                    inner.attach(receiver, 1);
                }
                // Shown once the thread exists, after the provider has settled its state.
                let mut warnings:Vec<String>=notice.into_iter().collect();
                if omp {
                    let (router, ()) = tokio::join!(
                        inner.register_omp_tools(&runtime, &config),
                        subscribe(&runtime),
                    );
                    let router = router?;
                    let identities = router.identities();
                    warnings.extend_from_slice(router.unavailable_servers());
                    {
                        let mut state = inner.state.lock().unwrap();
                        state.mapper.set_bridged_tools(&identities);
                        state.bridged_tools = identities;
                    }
                    *inner.host_tools.lock().unwrap() = Some(router);
                    if path.is_some()
                        && let Some(active_ids) = omp_subagent_roster(&runtime, None).await
                    {
                        inner.emit(json!({"type":"provider_subagent","provider":inner.spec.id,
                            "event":{"type":"reconcile","activeIds":active_ids}})).await?;
                        if let Some(snapshot) = &mut snapshot {
                            snapshot.active_ids = Some(active_ids.into_iter().collect());
                        }
                    }
                }
                let session_id=inner.state.lock().unwrap().native["sessionId"].clone();
                inner.emit(json!({"type":"thread_started","provider":inner.spec.id,"sessionId":session_id})).await?;
                if omp {
                    inner.install_omp_bridge(&runtime, 1);
                    let event = {
                        let state = inner.state.lock().unwrap();
                        let changed = restored_selection || (config["model"].is_string()
                            && config["model"] != state.config["model"])
                            || (persistence.is_some() && config["thinkingOptionId"] != *thinking_selector(&state.native));
                        changed.then(|| json!({"type":"model_changed","provider":inner.spec.id,
                            "model":state.config["model"],"thinkingOptionId":thinking_selector(&state.native),
                            "runtimeInfo":state.info(&inner.spec.id)}))
                    };
                    if let Some(event) = event { inner.emit(event).await?; }
                }
                for message in warnings{inner.warn(message).await?;}
                Ok::<_,anyhow::Error>(())
            }.await;
            if let Err(error) = initialize {
                inner.closed.store(true, Ordering::Release);
                inner.context.cancel.cancel();
                let router = inner.host_tools.lock().unwrap().take();
                if let Some(router) = router {
                    router.close().await;
                }
                runtime.close().await.ok();
                return Err(error);
            }
            tokio::spawn(Inner::maintain(
                Arc::downgrade(&inner),
                inner.maintenance_wake.clone(),
                inner.context.cancel.clone(),
            ));
        }
        let persistence_enabled = config["internal"] != true
            && config["persistSession"] != false
            && options["persistSession"] != false
            && !inner
                .spec
                .command
                .iter()
                .any(|arg| arg == "--no-session" || arg.starts_with("--no-session="));
        let tool_journal = if omp && persistence_enabled {
            let native = {
                let state = inner.state.lock().unwrap();
                state.native["sessionFile"]
                    .as_str()
                    .zip(state.native["sessionId"].as_str())
                    .map(|(file, id)| (file.to_owned(), id.to_owned()))
            };
            if let Some((file, id)) = native {
                let original = path
                    .as_deref()
                    .filter(|_| checkpoint_matches || snapshot.is_some());
                super::ToolJournal::for_session(
                    &inner.spec,
                    &file,
                    &id,
                    original,
                    snapshot.as_deref(),
                )
                .await
            } else {
                None
            }
        } else {
            None
        };
        Ok(Arc::new(Self {
            persistence_enabled,
            omp_draft: omp_draft && persistence_enabled,
            inner,
            capabilities: catalog::session_capabilities(
                omp,
                supports_mcp,
                !history_only && persistence_enabled,
            ),
            history_only,
            eval_images,
            initial_history: Mutex::new(snapshot.map(InitialHistory::Omp).or(loaded)),
            original_persistence: if history_only { persistence } else { None },
            replay_revision: Mutex::new(before),
            tool_journal,
        }))
    }
    /// Whether a native rewind result can be replayed from a persisted file.
    fn rewindable(&self) -> bool {
        let state = self.inner.state.lock().unwrap();
        self.capabilities["supportsRewindConversation"] == true
            && state.native["sessionFile"].is_string()
    }
    async fn prompt(&self, prompt: Value, options: Value, behavior: Option<&str>) -> Result<Value> {
        // Every refusal before the native request is spawned is proven undelivered.
        if self.history_only {
            return Err(PromptDeliveryError::not_delivered(
                "OMP history session cannot start a turn",
            ));
        }
        let _gate = self
            .inner
            .lock_operation()
            .await
            .map_err(|error| PromptDeliveryError::not_delivered(error.to_string()))?;
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(PromptDeliveryError::not_delivered(
                "Provider session is closed",
            ));
        }
        if self.inner.state.lock().unwrap().active.is_some() {
            return Err(PromptDeliveryError::not_delivered(
                "A provider turn is already active",
            ));
        }
        if self.inner.state.lock().unwrap().dead {
            return Err(PromptDeliveryError::not_delivered(
                "Provider session has ended",
            ));
        }
        let prompt = self
            .inner
            .prepare_omp_pastes(prompt)
            .await
            .map_err(|error| PromptDeliveryError::not_delivered(error.to_string()))?;
        let model = self.inner.state.lock().unwrap().native["model"].clone();
        let mut command = super::prompt::convert(&prompt, &model)
            .map_err(|error| PromptDeliveryError::not_delivered(error.to_string()))?;
        if self.inner.spec.family == "omp"
            && let Some((name, args)) = command["message"].as_str().and_then(omp_controls::slash)
        {
            if let Some(reason) = omp_controls::identity_block(name, args) {
                return Err(PromptDeliveryError::not_delivered(reason));
            }
            if name.eq_ignore_ascii_case("handoff") {
                if !self.legacy_local_handoff(name, args)
                    || !omp_controls::standalone(&prompt)
                    || behavior.is_some()
                {
                    return Err(PromptDeliveryError::not_delivered(
                        "Use /handoff as a standalone Passession command.",
                    ));
                }
                // Legacy OMP must see the exact built-in, including its flag.
                command["message"] = json!("/handoff --local");
            } else if name.eq_ignore_ascii_case("compact-cancel")
                || omp_controls::side_command(name, args)
            {
                return Err(PromptDeliveryError::not_delivered(format!(
                    "Use /{name} as a standalone Passession command."
                )));
            } else if let Some(reload) = omp_controls::Reload::parse(name, args) {
                if !omp_controls::standalone(&prompt) || behavior.is_some() {
                    return Err(PromptDeliveryError::not_delivered(
                        "Use OMP reload commands on their own, without attachments.",
                    ));
                }
                let not_sent =
                    |error: anyhow::Error| PromptDeliveryError::not_delivered(error.to_string());
                let reload = reload.map_err(not_sent)?;
                let runtime = self.inner.runtime().map_err(not_sent)?;
                command["message"] = json!(reload.message(&runtime).await.map_err(not_sent)?);
            }
        }
        command["type"] = json!("prompt");
        if let Some(behavior) = behavior {
            command["streamingBehavior"] = json!(behavior);
        }
        let turn = uuid::Uuid::new_v4().to_string();
        let generation = self.inner.generation.load(Ordering::Acquire);
        let (acknowledged, acknowledgement) = watch::channel(None);
        {
            let mut state = self.inner.state.lock().unwrap();
            state.active = Some(turn.clone());
            state.refresh_after_prompt = self.inner.spec.family == "omp"
                && command["message"]
                    .as_str()
                    .and_then(omp_controls::slash)
                    .is_some_and(|(name, args)| omp_controls::refresh_after_command(name, args));
            state.prompt_epoch += 1;
            state.turn_has_user = false;
            state.live = !std::mem::take(&mut state.operator_stopped);
            if std::mem::take(&mut state.settling) {
                self.inner.settle_changed.send_replace(());
            }
            state.acknowledgement = Some((turn.clone(), acknowledgement));
            state.mapper.begin_turn(&turn);
            state.mapper.queue_client_message(
                command["message"].as_str().unwrap_or(""),
                options["clientMessageId"].as_str(),
            );
        }
        self.inner.maintenance_wake.notify_one();
        if behavior.is_some() {
            let event = self.inner.state.lock().unwrap().mapper.announce_turn();
            self.inner.emit(event).await?;
        }
        let inner = self.inner.clone();
        let return_turn = turn.clone();
        let slash = command["message"]
            .as_str()
            .is_some_and(|text| text.trim_start().starts_with('/'));
        let request_timeout = {
            let state = inner.state.lock().unwrap();
            launch::timeout(&inner.spec, &state.config)
        };
        // Keep the operation gate until the prompt is on the wire. Waiting for
        // the RPC *reply* here would deadlock prompts requiring permission.
        let (written, admission) = oneshot::channel();
        tokio::spawn(async move {
            // A late result may only change state still owned by this exact
            // turn and runtime generation; a newer turn must never be ended.
            let owns = |state: &State| {
                !state.dead
                    && state.active.as_deref() == Some(turn.as_str())
                    && inner.generation.load(Ordering::Acquire) == generation
            };
            let outcome = match inner.runtime() {
                Ok(runtime) => {
                    runtime
                        .request_with_id(
                            turn.clone(),
                            command,
                            Some(request_timeout),
                            Some(move || {
                                let _ = written.send(());
                            }),
                        )
                        .await
                }
                Err(error) => Err(RequestError {
                    request_id: String::new(),
                    may_have_been_sent: false,
                    source: error.into(),
                }
                .into()),
            };
            acknowledged.send_replace(Some(match &outcome {
                Ok((id, ack)) => PromptAck::Accepted(
                    json!({"nativeRequestId":id,"agentInvoked":ack.get("agentInvoked").cloned().unwrap_or(Value::Null)}),
                ),
                Err(error) if error.is::<CommandError>() => PromptAck::Rejected(error.to_string()),
                Err(error)
                    if error
                        .downcast_ref::<RequestError>()
                        .is_some_and(|error| !error.may_have_been_sent) =>
                {
                    PromptAck::NotDelivered(error.to_string())
                }
                Err(error) => PromptAck::Unknown(error.to_string()),
            }));
            match outcome {
                Ok((id, ack)) => {
                    // Pi slash commands can omit both agentInvoked and a result.
                    // OMP always supplies a local ACK or a correlated result.
                    if inner.spec.family == "pi" && slash && ack["agentInvoked"].is_null() {
                        tokio::task::yield_now().await;
                        if let Ok(native) = inner.refresh().await
                            && native["isStreaming"] != true
                            && native["isCompacting"] != true
                            && native["queuedMessageCount"].as_u64().unwrap_or(0) == 0
                        {
                            let _ = inner
                                .frame(
                                    json!({"type":"prompt_result","id":id,"agentInvoked":false}),
                                    generation,
                                )
                                .await;
                        }
                    }
                }
                Err(error) => {
                    let mut events = {
                        let mut state = inner.state.lock().unwrap();
                        if !owns(&state) {
                            return;
                        }
                        state.mapper.undispatched_requests()
                    };
                    let reason = error.to_string();
                    let kind = if reason.to_lowercase().contains("abort") {
                        "turn_canceled"
                    } else {
                        "turn_failed"
                    };
                    events.push(json!({"type":kind,"provider":inner.spec.id,
                        "turnId":turn,"error":reason,"reason":reason}));
                    let _ = inner.accept_events(events).await;
                    // accept_events released this turn; a newer prompt may have
                    // begun its mapper turn during that await.
                    let mut state = inner.state.lock().unwrap();
                    if inner.generation.load(Ordering::Acquire) == generation
                        && state.mapper.active_turn_id() == Some(turn.as_str())
                    {
                        state.mapper.end_turn();
                    }
                }
            }
        });
        let _ = admission.await;
        Ok(json!({"turnId":return_turn}))
    }
}
#[async_trait]
impl AgentSession for Session {
    fn provider(&self) -> &str {
        &self.inner.spec.id
    }
    fn native_id(&self) -> Option<String> {
        self.inner.state.lock().unwrap().native["sessionId"]
            .as_str()
            .map(str::to_owned)
    }
    fn capabilities(&self) -> &Value {
        &self.capabilities
    }
    fn features(&self) -> Arc<[Value]> {
        self.inner.state.lock().unwrap().features.clone()
    }
    fn initial_timeline(&self) -> &[Value] {
        &[]
    }
    fn describe_persistence(&self) -> Option<Value> {
        if let Some(handle) = &self.original_persistence {
            return Some(handle.clone());
        }
        let state = self.inner.state.lock().unwrap();
        let mut metadata = json!({"cwd":state.config["cwd"]});
        for key in ["model", "thinkingOptionId"] {
            if let Some(v) = state.config.get(key).filter(|v| !v.is_null()) {
                metadata[key] = v.clone();
            }
        }
        if let Some(mode) = &state.mode {
            metadata["modeId"] = json!(mode);
        }
        if self.inner.spec.family == "omp" {
            metadata["ompDraft"] = json!(self.omp_draft && state.native["messageCount"] == 0);
            if state.bridged_tools.is_array() {
                metadata["bridgedTools"] = state.bridged_tools.clone();
            }
        }
        let id = state.native["sessionId"].as_str()?;
        let mut handle = json!({"provider":self.provider(),"sessionId":id,"metadata":metadata});
        if let Some(path) = state.native["sessionFile"].as_str() {
            handle["nativeHandle"] = json!(path);
        }
        Some(handle)
    }
    fn pending_permissions(&self) -> Vec<Value> {
        self.inner
            .state
            .lock()
            .unwrap()
            .mapper
            .pending_permissions()
    }
    fn usage_session(&self) -> Option<Value> {
        if self.history_only || self.inner.closed.load(Ordering::Acquire) {
            return None;
        }
        let state = self.inner.state.lock().unwrap();
        let mut usage = json!({"provider":self.inner.spec.id,"providerFamily":self.inner.spec.family,"cwd":state.config["cwd"],"env":self.inner.usage_env,"command":self.inner.usage_command,"sessionKey":self.inner.usage_key});
        if let Some(file) = &state.resumed_file {
            usage["sessionFile"] = json!(file);
        }
        if let Some(model) = catalog::model_id(&state.native["model"]) {
            usage["model"] = json!(model);
        }
        if let Some((provider, feature)) = &state.account
            && state.native["model"]["provider"] == *provider
            && let Some(options) = feature["options"].as_array()
        {
            usage["oauthTargets"] = Value::Array(
                options
                    .iter()
                    .filter(|option| option["id"] != "automatic")
                    .map(|option| option["id"].clone())
                    .collect(),
            );
        }
        if let Some((provider, session, analytics)) = &state.usage_analytics
            && state.native["sessionId"] == *session
            && state.native["model"]["provider"] == *provider
        {
            if let Some(credential) = analytics["active"].as_i64() {
                usage["activeUsageCredential"] = json!(credential);
            }
            if analytics["totalTokens"]
                .as_u64()
                .is_some_and(|tokens| tokens > 0)
            {
                usage["usageAnalytics"] = analytics.clone();
                usage["usageAnalytics"]
                    .as_object_mut()
                    .unwrap()
                    .remove("active");
                usage["nativeUsageSession"] = json!(session);
            }
        }
        Some(usage)
    }
    async fn unload_readiness(&self) -> UnloadReadiness {
        if self.inner.closed.load(Ordering::Acquire) || self.history_only {
            return UnloadReadiness::Unknown;
        }
        let Ok(_operation) = self.inner.operation.try_lock() else {
            return UnloadReadiness::Busy;
        };
        if self.inner.login_active.load(Ordering::Acquire)
            || self.inner.bash_active.load(Ordering::Acquire)
        {
            return UnloadReadiness::Busy;
        }
        let Ok(runtime) = self.inner.runtime() else {
            return UnloadReadiness::Unknown;
        };
        let Ok((_, native)) = runtime
            .request_with_timeout(json!({"type":"get_state"}), Some(Duration::from_secs(2)))
            .await
        else {
            return UnloadReadiness::Unknown;
        };
        if !runtime.is_running() || self.inner.closed.load(Ordering::Acquire) {
            return UnloadReadiness::Unknown;
        }
        let state = self.inner.state.lock().unwrap();
        if state.dead {
            return UnloadReadiness::Unknown;
        }
        let adapter_busy = state.busy()
            || self.inner.manual_compaction.load(Ordering::Acquire)
            || self
                .inner
                .host_tools
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|router| router.has_pending_calls());
        // The handle persisted by describe_persistence must name this same file.
        let resumable = self.persistence_enabled
            && state.native["sessionId"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
            && native["sessionFile"].as_str().is_some_and(|path| {
                !path.is_empty() && state.native["sessionFile"].as_str() == Some(path)
            });
        runtime_unload_readiness(&native, adapter_busy, resumable)
    }
    async fn start_turn(&self, prompt: Value, options: Value) -> Result<Value> {
        self.prompt(prompt, options, None).await
    }
    fn native_acknowledgement(&self, turn_id: &str) -> Option<PromptAckFuture> {
        let mut receiver = {
            let mut state = self.inner.state.lock().unwrap();
            if state.acknowledgement.as_ref()?.0 != turn_id {
                return None;
            }
            state.acknowledgement.take()?.1
        };
        Some(Box::pin(async move {
            match receiver.wait_for(Option::is_some).await {
                Ok(ack) => ack.clone().expect("acknowledgement is present"),
                Err(_) => PromptAck::Unknown(
                    "OMP prompt acknowledgement owner ended without a result".to_owned(),
                ),
            }
        }))
    }
    async fn steer_active_turn(&self, prompt: Value, options: Value) -> Result<Value> {
        let omp = self.inner.spec.family == "omp";
        let _gate = if omp {
            Some(
                self.inner
                    .lock_operation()
                    .await
                    .map_err(|error| PromptDeliveryError::not_delivered(error.to_string()))?,
            )
        } else {
            None
        };
        let prompt = self
            .inner
            .prepare_omp_pastes(prompt)
            .await
            .map_err(|error| PromptDeliveryError::not_delivered(error.to_string()))?;
        let expected = options["expectedTurnId"].as_str();
        let (mut command, timeout) = {
            let state = self.inner.state.lock().unwrap();
            if self.inner.closed.load(Ordering::Acquire)
                || state.active.is_none()
                || state.active.as_deref() != expected
            {
                return Ok(json!({"status":"unavailable"}));
            }
            (
                super::prompt::convert(&prompt, &state.native["model"])?,
                launch::steer_timeout(&self.inner.spec, &state.config),
            )
        };
        if command["message"]
            .as_str()
            .is_some_and(|s| s.trim_start().starts_with('/'))
        {
            if omp {
                return Err(PromptDeliveryError::not_delivered(
                    "OMP cannot steer a slash command. Send it separately.",
                ));
            }
            return Ok(json!({"status":"unavailable"}));
        }
        command["type"] = json!("steer");
        let runtime = self
            .inner
            .runtime()
            .map_err(|error| PromptDeliveryError::not_delivered(error.to_string()))?;
        let text = command["message"].as_str().unwrap_or_default().to_owned();
        let client = options["clientMessageId"].as_str();
        let permissions = if options["clearPendingPermissions"] == true {
            self.pending_permissions()
        } else {
            Vec::new()
        };
        if omp {
            let mut state = self.inner.state.lock().unwrap();
            if state.active.as_deref() != expected {
                return Ok(json!({"status":"unavailable"}));
            }
            state.mapper.queue_client_message(&text, client);
        }
        if let Err(error) = runtime.request_with_timeout(command, Some(timeout)).await {
            if omp {
                let mut state = self.inner.state.lock().unwrap();
                let refused = error.is::<CommandError>()
                    || error
                        .downcast_ref::<RequestError>()
                        .is_some_and(|error| !error.may_have_been_sent);
                if refused && state.active.as_deref() == expected {
                    state.mapper.forget_client_message(&text, client);
                }
                if error.is::<CommandError>() {
                    return Err(PromptDeliveryError::rejected(error.to_string()));
                }
            } else {
                let text = error.to_string().to_lowercase();
                if text.contains("unknown command")
                    || text.contains("not streaming")
                    || text.contains("no active")
                    || text.contains("extension command")
                {
                    return Ok(json!({"status":"unavailable"}));
                }
            }
            if error
                .downcast_ref::<RequestError>()
                .is_some_and(|error| !error.may_have_been_sent)
            {
                return Err(PromptDeliveryError::not_delivered(error.to_string()));
            }
            return Err(error);
        }
        {
            let mut state = self.inner.state.lock().unwrap();
            if state.active.as_deref() != expected {
                // The provider owns the steer even if a terminal frame overtook
                // its ACK. Never retry it or dismiss the next turn's cards.
                return Ok(json!({"status":"accepted","recordsOnDelivery":omp}));
            }
            if !omp {
                state.mapper.queue_client_message(&text, client);
            }
        }
        if !permissions.is_empty() {
            let pending = self.pending_permissions();
            for request in permissions {
                if let Some(id) = request["id"].as_str()
                    && pending.iter().any(|p| p["id"] == id)
                    && let Err(error) = self.respond_to_permission(id, json!({
                        "behavior":"deny","message":"The user sent a message instead of approving."
                    })).await
                    && let Err(report_error) = self.inner.warn(error.to_string()).await
                {
                    tracing::error!(%error, %report_error, "Failed to report permission cleanup after accepted steer");
                }
            }
        }
        // OMP reads a steer at its next step and then reports it as a user message carrying
        // this client message id; that report is where the message belongs in the timeline.
        Ok(json!({"status":"accepted","recordsOnDelivery":omp}))
    }
    fn tool_journal(&self) -> Option<super::ToolJournal> {
        self.tool_journal.clone()
    }
    async fn history_revision(&self) -> Option<Value> {
        if self.inner.spec.family != "omp" {
            return None;
        }
        let path = {
            let state = self.inner.state.lock().unwrap();
            if !state.followed_children.is_empty() {
                return None;
            }
            state.native["sessionFile"].as_str()?.to_owned()
        };
        let native = crate::providers::api::native_file_revision(Path::new(&path)).await?;
        Some(omp_revision(native))
    }
    async fn stream_history(&self, sink: EventSink) -> Result<HistoryCoverage> {
        let initial = self.initial_history.lock().unwrap().take();
        let revision = self.replay_revision.lock().unwrap().take();
        let replay = match initial {
            Some(InitialHistory::Pi(history)) => {
                for event in history.events {
                    sink.emit(event).await?;
                }
                return Ok(if history.complete {
                    HistoryCoverage::Complete
                } else {
                    HistoryCoverage::Unverified
                });
            }
            Some(InitialHistory::Omp(snapshot)) => {
                let (coverage, childless) = snapshot
                    .stream(self.provider(), self.eval_images.as_ref(), &sink)
                    .await?;
                Some((revision, coverage, childless))
            }
            None if self.inner.spec.family == "omp" => {
                let before = self.history_revision().await;
                let (path, metadata, phases) = if let Some(handle) = &self.original_persistence {
                    (
                        handle["nativeHandle"].as_str().map(str::to_owned),
                        json!({"bridgedTools":handle["metadata"]["bridgedTools"]}),
                        Value::Null,
                    )
                } else {
                    let state = self.inner.state.lock().unwrap();
                    (
                        state.native["sessionFile"].as_str().map(str::to_owned),
                        json!({"bridgedTools":state.bridged_tools}),
                        state.native["todoPhases"].clone(),
                    )
                };
                let (coverage, childless) = if let Some(path) = path {
                    history::stream_omp(
                        self.provider(),
                        Path::new(&path),
                        None,
                        &metadata,
                        self.eval_images.as_ref(),
                        self.history_only,
                        sink.clone(),
                    )
                    .await?
                } else {
                    (HistoryCoverage::Unverified, true)
                };
                if let Some(todo) = history::todo_from_phases(&phases) {
                    sink.emit(json!({"type":"timeline","provider":self.provider(),"item":todo}))
                        .await?;
                }
                Some((before, coverage, childless))
            }
            None => None,
        };
        if let Some((before, coverage, childless)) = replay {
            if coverage == HistoryCoverage::Complete
                && childless
                && before.is_some()
                && before == self.history_revision().await
            {
                sink.emit(json!({"type":"history_checkpoint","revision":before}))
                    .await?;
            }
            return Ok(coverage);
        }
        // Only the leaf-verified native file is complete. The context-window
        // replay below may be compacted or drained, so it stays unverified.
        if let Some(history) = self.inner.pi_file_history().await? {
            for event in history.events {
                sink.emit(event).await?;
            }
            return Ok(HistoryCoverage::Complete);
        }
        let response = self
            .inner
            .runtime()?
            .request(json!({"type":"get_messages"}))
            .await?;
        let mut mapper = Mapper::new(&self.inner.spec.family, self.provider());
        let entries = self.inner.state.lock().unwrap().context_entries.clone();
        let mut index = 0;
        for message in response["messages"].as_array().into_iter().flatten() {
            let mut message = message.clone();
            if message["role"] == "user" {
                if let Some(entry) = entries.get(index) {
                    message["id"] = entry["id"].clone();
                }
                index += 1;
            }
            for event in mapper.replay_message(&message, message["id"].as_str()) {
                sink.emit(event).await?;
            }
        }
        Ok(HistoryCoverage::Unverified)
    }
    async fn runtime_info(&self) -> Result<Value> {
        if !self.history_only {
            self.inner.refresh().await?;
        }
        Ok(self.inner.state.lock().unwrap().info(self.provider()))
    }
    async fn available_modes(&self) -> Result<Vec<Value>> {
        Ok(catalog::modes(self.inner.spec.family == "omp")
            .iter()
            .map(|mode| json!(mode))
            .collect())
    }
    async fn current_mode(&self) -> Result<Option<String>> {
        Ok(self.inner.state.lock().unwrap().mode.clone())
    }
    async fn set_mode(&self, mode: &str) -> Result<Option<Value>> {
        if self.history_only {
            bail!("OMP history session cannot change mode");
        }
        if self.inner.spec.family != "omp" {
            bail!("Pi does not expose selectable modes");
        }
        if launch::omp_approval(mode).is_none() {
            bail!("Invalid OMP mode '{mode}'");
        }
        let _gate = self.inner.lock_operation().await?;
        {
            let state = self.inner.state.lock().unwrap();
            if state.mode.as_deref() == Some(mode) {
                return Ok(None);
            }
            if state.active.is_some()
                || state.native["isStreaming"] == true
                || state.native["isCompacting"] == true
                || self.inner.bash_active.load(Ordering::Acquire)
            {
                return Ok(Some(
                    json!({"type":"warning","message":"Change approval mode once the current turn or OMP control ends"}),
                ));
            }
        }
        self.inner.restart(mode).await?;
        Ok(None)
    }
    async fn respond_to_permission(&self, id: &str, response: Value) -> Result<Option<Value>> {
        if self.history_only {
            bail!("OMP history session cannot answer permissions");
        }
        let (frame, extra, sensitive) = {
            let mut state = self.inner.state.lock().unwrap();
            let frame = state.mapper.permission_response(id, &response)?;
            (
                frame,
                state.mapper.drain_responses(),
                state.login_responses.contains(id),
            )
        };
        let runtime = self.inner.runtime()?;
        if !frame.is_null() {
            runtime.send(&frame).await?;
        }
        for frame in extra {
            runtime.send(&frame).await?;
        }
        let turn = {
            let mut state = self.inner.state.lock().unwrap();
            state.login_responses.remove(id);
            state.active.clone()
        };
        let resolution = if sensitive {
            json!({"behavior":if matches!(response["behavior"].as_str(), Some("deny" | "cancel")){"deny"}else{"allow"}})
        } else {
            response
        };
        let mut event = json!({"type":"permission_resolved","provider":self.provider(),"requestId":id,"resolution":resolution});
        if let Some(turn) = turn {
            event["turnId"] = json!(turn);
        }
        self.inner.emit(event).await?;
        Ok(None)
    }
    async fn interrupt(&self) -> Result<()> {
        if self.history_only {
            return Ok(());
        }
        let generation = self.inner.generation.load(Ordering::Acquire);
        let captured = self.inner.state.lock().unwrap().active.clone();
        let runtime = self.inner.runtime()?;
        if self.inner.spec.family == "pi"
            && let Err(error) = runtime.stop_work(json!({"type":"clear_queue"})).await
        {
            let text = error.to_string().to_lowercase();
            if !(text.contains("clear_queue")
                && (text.contains("unknown command")
                    || text.contains("not supported")
                    || text.contains("unrecognized")))
            {
                return Err(error);
            }
        }
        let restored = if self.inner.spec.family == "omp" {
            let queue = self.inner.abort_omp_loop(&runtime).await?;
            omp_controls::withdrawn_messages(&queue)
        } else {
            runtime.stop_work(json!({"type":"abort"})).await?;
            None
        };
        let _frames = self.inner.frame_gate.lock().await;
        let (turn, events) = {
            let mut state = self.inner.state.lock().unwrap();
            if self.inner.generation.load(Ordering::Acquire) != generation
                || (state.active.is_some() && state.active != captured)
            {
                return Ok(());
            }
            state.shown_queue = None;
            let events = state.mapper.cancel_work();
            state.mapper.end_turn();
            (state.active.clone(), events)
        };
        self.inner.accept_events(events).await?;
        if let Some(item) = restored {
            self.inner
                .emit(json!({"type":"timeline","provider":self.provider(),"item":item}))
                .await?;
        }
        if let Some(turn) = turn {
            self.inner.accept_events(vec![json!({"type":"turn_canceled","provider":self.provider(),"turnId":turn,"reason":"interrupted"})]).await?;
        }
        Ok(())
    }
    async fn interrupt_user_work(&self, foreground: bool) -> Result<()> {
        if self.history_only || self.inner.spec.family != "omp" {
            return if foreground {
                self.interrupt().await
            } else {
                Ok(())
            };
        }
        let generation = self.inner.generation.load(Ordering::Acquire);
        let turn = self.inner.state.lock().unwrap().active.clone();
        let _gate = self.inner.lock_operation().await?;
        let runtime = self.inner.runtime()?;
        if !runtime.is_running() || self.inner.generation.load(Ordering::Acquire) != generation {
            return Ok(());
        }
        let abort = {
            let mut state = self.inner.state.lock().unwrap();
            if state.active.is_some() && (state.active != turn || !foreground) {
                return Ok(());
            }
            let abort = foreground || state.omp_compaction.is_some();
            if abort {
                let mut children = OmpChildren::default();
                children.observe_mapper(&state.mapper);
                state.stopping = Some(children);
            }
            abort
        };
        let _stop = PendingStop(&self.inner.state);
        if abort {
            // OMP 19.5 aborts retry backoff and compaction and withdraws
            // unread input in this same RPC, including for a paused parent.
            self.interrupt().await?;
            if !runtime.is_running() {
                return Ok(());
            }
            // An abort before manual_compaction_start has no matching end.
            if let Some(reply) = self.inner.state.lock().unwrap().omp_compaction.take() {
                let _ = reply.send(Err(anyhow!(
                    "OMP stopped before reporting a compaction outcome"
                )));
            }
        }
        let mut children = self.inner.capture_omp_children(&runtime).await?;
        {
            let mut state = self.inner.state.lock().unwrap();
            if let Some(prior) = state.stopping.take() {
                children.calls.extend(prior.calls);
                children.owners.extend(prior.owners);
            }
            if !children.owners.is_empty() {
                state.operator_stopped = true;
                state.live = false;
            }
        }
        self.inner
            .cancel_omp_children(&runtime, children, OmpStopScope::Session)
            .await?;
        self.inner.release_omp_pause().await
    }
    fn provider_tasks(&self) -> Vec<Value> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Vec::new();
        }
        self.inner.state.lock().unwrap().background_jobs.clone()
    }
    async fn stop_provider_task(&self, token: uuid::Uuid) -> Result<()> {
        let _gate = self.inner.lock_operation().await?;
        let command = self
            .inner
            .account_command()
            .ok_or_else(|| anyhow!("This session has no live OMP job controls"))?;
        let key = token.to_string();
        let offered = |state: &State| state.background_jobs.iter().any(|job| job["token"] == key);
        {
            let state = self.inner.state.lock().unwrap();
            ensure!(
                state.account_command_available && offered(&state),
                "This background job is no longer running"
            );
        }
        let reply = self
            .inner
            .extension(&command, json!({"cancelToken":token}))
            .await?;
        // The extension publishes the replacement inventory before acknowledging.
        ensure!(
            reply["result"] == true && !offered(&self.inner.state.lock().unwrap()),
            "OMP did not confirm the background job stopped"
        );
        Ok(())
    }
    async fn close(&self) -> Result<()> {
        if self.inner.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        self.inner.context.cancel.cancel();
        let router = self.inner.host_tools.lock().unwrap().take();
        if let Some(router) = router {
            router.close().await;
        }
        {
            let mut state = self.inner.state.lock().unwrap();
            state.omp_command = None;
            for (_, sender) in state.extension_results.drain() {
                let _ = sender.send(Err(anyhow!("Pi session closed")));
            }
        }
        let runtime = self.inner.runtime.lock().unwrap().take();
        let result = if let Some(runtime) = runtime {
            runtime.close().await
        } else {
            Ok(())
        };
        self.inner.assets.lock().unwrap().take();
        result?;
        // Closing suppresses transport frames, so process_exit cannot settle children here.
        let _frames = self.inner.frame_gate.lock().await;
        let events = {
            let mut state = self.inner.state.lock().unwrap();
            let mut events = state.mapper.close_work();
            events.extend(state.btw.interrupt(self.provider()));
            events
        };
        self.inner.accept_events(events).await?;
        Ok(())
    }
    async fn list_commands(&self) -> Result<Vec<Value>> {
        if self.inner.spec.family == "omp" {
            self.inner.load_omp_commands(None).await?;
            let state = self.inner.state.lock().unwrap();
            let mut commands = state.commands.clone().context("OMP session changed")?;
            if state.account_command_available {
                state.controls.add_commands(&mut commands);
            }
            return Ok(commands);
        }
        let response = self
            .inner
            .runtime()?
            .request(json!({"type":"get_commands"}))
            .await?;
        Ok(catalog::commands(
            response["commands"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            false,
        ))
    }
    async fn set_model(&self, model: Option<&str>) -> Result<()> {
        let Some(model) = model.filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        let (provider, id) = model
            .split_once('/')
            .or_else(|| model.split_once(':'))
            .filter(|(p, i)| !p.is_empty() && !i.is_empty())
            .ok_or_else(|| anyhow!("Model id must include a provider: {model}"))?;
        let _gate = self.inner.lock_operation().await?;
        let runtime = self.inner.runtime()?;
        let command = || json!({"type":"set_model","provider":provider,"modelId":id});
        let result = match runtime.request(command()).await {
            Err(error)
                if self.inner.spec.family == "omp"
                    && error.downcast_ref::<CommandError>().is_some_and(|error| {
                        error
                            .0
                            .strip_prefix("Model not found: ")
                            .and_then(|selector| selector.split_once('/'))
                            == Some((provider, id))
                    }) =>
            {
                // This exact rejection happens before native selection, so a retry is safe.
                if !self.inner.sync_manual_model_catalog(provider, id).await {
                    return Err(error);
                }
                runtime.request(command()).await?
            }
            result => result?,
        };
        if self.inner.spec.family == "omp" {
            let native = self.inner.refresh_control_state().await?;
            ensure!(
                native["model"]["provider"] == provider && native["model"]["id"] == id,
                "OMP did not select the exact requested model {provider}/{id}"
            );
        } else {
            self.inner.refresh().await?;
            self.inner.state.lock().unwrap().config["model"] =
                json!(catalog::model_id(&result).unwrap_or_else(|| model.into()));
        }
        Ok(())
    }
    async fn set_thinking_option(&self, option: Option<&str>) -> Result<Option<Value>> {
        let _gate = self.inner.lock_operation().await?;
        let omp = self.inner.spec.family == "omp";
        let level = if omp {
            if let Some(requested) = option {
                let state = self.inner.state.lock().unwrap();
                ensure!(
                    catalog::valid_thinking(requested, true)
                        && state.native["thinkingLevels"]
                            .as_array()
                            .is_some_and(|levels| levels.iter().any(|v| v == requested)),
                    "The current OMP session does not offer that thinking level"
                );
            }
            option.unwrap_or("inherit")
        } else {
            option
                .filter(|s| catalog::valid_thinking(s, false))
                .unwrap_or("medium")
        };
        self.inner
            .runtime()?
            .request(json!({"type":"set_thinking_level","level":level}))
            .await?;
        let native = self.inner.refresh().await?;
        let selected = if omp {
            thinking_selector(&native).clone()
        } else {
            json!(level)
        };
        if omp && option.is_some() && selected != level {
            self.inner.publish_control_state(&native).await?;
            bail!("OMP applied a different thinking level. Review the current session options.");
        }
        self.inner.state.lock().unwrap().config["thinkingOptionId"] = selected;
        Ok(None)
    }
    async fn set_feature(&self, feature: &str, value: Value) -> Result<()> {
        if self.inner.spec.family == "omp" && feature == "oauth_account" {
            return self.inner.set_oauth_account(&value).await;
        }
        if self.inner.spec.family == "omp"
            && matches!(
                feature,
                "precise_mode" | "text_tool_calls" | "wait_watchdog"
            )
        {
            return self.inner.set_session_control(feature, &value).await;
        }
        if self.inner.spec.family == "omp" && feature == "omp_plan_mode" {
            return self
                .inner
                .set_plan_mode(
                    value
                        .as_bool()
                        .context("OMP plan mode requires a boolean")?,
                )
                .await;
        }
        if self.inner.spec.family != "omp" || feature != "fast_mode" {
            bail!("Unknown provider feature: {feature}");
        }
        let enabled = value
            .as_bool()
            .context("OMP fast mode requires a boolean")?;
        let _gate = self.inner.lock_operation().await?;
        ensure!(
            catalog::can_set_fast(&self.inner.state.lock().unwrap().native, enabled),
            "OMP fast mode is unavailable for the current model"
        );
        let result = self
            .inner
            .runtime()?
            .request(json!({"type":"set_fast_mode","enabled":value}))
            .await?;
        let event = {
            let mut state = self.inner.state.lock().unwrap();
            state.native["fastModeEnabled"] = result["enabled"].clone();
            state.native["fastModeActive"] = result["active"].clone();
            if !state.config["featureValues"].is_object() {
                state.config["featureValues"] = json!({});
            }
            state.config["featureValues"]["fast_mode"] = result["enabled"].clone();
            state.update_features();
            self.inner.session_info_event(&state)
        };
        self.inner.emit(event).await
    }
    async fn rewind(&self, target: RewindTarget, id: &str) -> Result<()> {
        if target != RewindTarget::Conversation {
            bail!("Provider does not support file rewind");
        }
        let _gate = self.inner.lock_operation().await?;
        let id = id.trim();
        {
            let state = self.inner.state.lock().unwrap();
            if state.active.is_some() {
                bail!("Cannot rewind conversation while a turn is active");
            }
            if state.dead || self.history_only {
                bail!("Cannot rewind conversation without a live provider session");
            }
        }
        if id.trim().is_empty() {
            bail!("Rewind requires a user message id");
        }
        // The manager replaces canonical history from stream_history after this
        // returns. A native mutation whose result cannot be replayed completely
        // would strand the provider ahead of canonical history, so refuse first.
        if !self.rewindable() {
            bail!(
                "Conversation rewind requires a persisted native session file; the conversation was not changed"
            );
        }
        if self.inner.spec.family == "omp" {
            let entry;
            let id = if id.starts_with(super::events::OMP_USER_PREFIX) {
                let file = self.inner.state.lock().unwrap().native["sessionFile"]
                    .as_str()
                    .ok_or_else(|| anyhow!("OMP session file unavailable"))?
                    .to_owned();
                entry = history::omp_rewind_entry(Path::new(&file), id).await?;
                entry.as_str()
            } else {
                id
            };
            let result = self
                .inner
                .runtime()?
                .request(json!({"type":"branch","entryId":id}))
                .await?;
            if result["cancelled"] == true {
                bail!("OMP branch was cancelled");
            }
            if !result["text"].is_string() {
                bail!("OMP branch response did not include restored prompt text");
            }
            // OMP switches journals. The selected prompt is excluded from the
            // new file, so it can never be the replay leaf of that file.
            self.initial_history.lock().unwrap().take();
            self.replay_revision.lock().unwrap().take();
            {
                let mut state = self.inner.state.lock().unwrap();
                state.mapper.end_turn();
                state.shown_queue = None;
            }
            let native = self.inner.refresh().await?;
            self.inner
                .emit(json!({"type":"thread_started","provider":self.provider(),
                "sessionId":native["sessionId"]}))
                .await?;
            self.inner.publish_control_state(&native).await?;
            self.inner.poll_usage(None).await;
            return Ok(());
        } else {
            if self.inner.pi_file_history().await?.is_none() {
                bail!(
                    "Pi rewind requires a persisted, complete native session file whose leaf matches the live session; the conversation was not changed"
                );
            }
            if !self
                .inner
                .state
                .lock()
                .unwrap()
                .tree_entries
                .iter()
                .any(|e| e["id"] == id)
            {
                bail!("Pi rewind target {id} was not found in captured tree entries");
            }
            self.inner
                .extension("psess_tree", json!({"targetId":id}))
                .await?;
        }
        self.inner.refresh().await?;
        self.inner.state.lock().unwrap().mapper.end_turn();
        Ok(())
    }
    fn is_side_question_command(&self, prompt: &Value) -> bool {
        self.inner.spec.family == "omp"
            && omp_controls::operator_slash(prompt)
                .is_some_and(|(name, args)| omp_controls::side_command(name, args))
    }
    fn prepare_out_of_band(
        self: Arc<Self>,
        prompt: &Value,
    ) -> Option<futures_util::future::BoxFuture<'static, Result<()>>> {
        let omp = self.inner.spec.family == "omp";
        let (name, args) = if omp {
            omp_controls::operator_slash(prompt)?
        } else {
            let text = prompt.as_str()?.trim().strip_prefix('/')?;
            let (name, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
            (name, args.trim())
        };
        enum Command {
            Compact,
            AutoCompact,
            OmpControl,
            Prompt(&'static str),
        }
        let standalone = !omp || omp_controls::standalone(prompt);
        if omp && let Some(reload) = omp_controls::Reload::parse(name, args) {
            return Some(Box::pin(async move {
                ensure!(standalone, "Use OMP reload commands without attachments.");
                self.inner.reload_omp(reload?).await
            }));
        }
        let name = name.to_lowercase();
        let command = match name.as_str() {
            "compact" => Command::Compact,
            "autocompact" => Command::AutoCompact,
            name if omp && standalone && self.legacy_local_handoff(name, args) => return None,
            name if omp && omp_controls::is_control(name, args) => Command::OmpControl,
            "steer" | "follow-up" if omp && !args.is_empty() => {
                Command::Prompt(if name == "steer" { "steer" } else { "followUp" })
            }
            _ => return None,
        };
        if !standalone {
            return Some(Box::pin(async move {
                bail!("Use /{name} without attachments.")
            }));
        }
        let args = args.to_owned();
        Some(Box::pin(async move {
            match command {
                Command::Compact => {
                    if self.inner.manual_compaction.swap(true, Ordering::AcqRel) {
                        bail!("A compact command is already running");
                    }
                    let _guard = CompactionGuard(&self.inner);
                    self.inner
                        .compaction_started
                        .store(false, Ordering::Release);
                    if self.inner.spec.family == "omp" {
                        return self.inner.compact_omp(&args).await;
                    }
                    let mut command = json!({"type":"compact"});
                    if !args.is_empty() {
                        command["customInstructions"] = json!(args);
                    }
                    let result = self
                        .inner
                        .runtime()?
                        .request_with_timeout(command, None)
                        .await;
                    if let Err(error) = result {
                        // Pi reports only compaction_start on failure.
                        if self.inner.compaction_started.swap(false, Ordering::AcqRel) {
                            self.inner.emit(json!({"type":"timeline","provider":self.provider(),"item":{"type":"compaction","status":"failed","trigger":"manual"}})).await?;
                        }
                        self.inner
                            .out_of_band_message(format!(
                                "[Error] Failed to compact context: {error}"
                            ))
                            .await?;
                    }
                }
                Command::AutoCompact => {
                    let enabled = match args.to_lowercase().as_str() {
                        "on" | "true" | "enable" | "enabled" => true,
                        "off" | "false" | "disable" | "disabled" => false,
                        "" | "toggle" => {
                            let state = self.inner.refresh().await?;
                            let Some(enabled) = state["autoCompactionEnabled"].as_bool() else {
                                self.inner.out_of_band_message("[Error] Auto-compaction state is unavailable. Use /autocompact on or /autocompact off.".into()).await?;
                                return Ok(());
                            };
                            !enabled
                        }
                        _ => {
                            self.inner
                                .out_of_band_message(
                                    "[Error] Usage: /autocompact [on|off|toggle]".into(),
                                )
                                .await?;
                            return Ok(());
                        }
                    };
                    match self
                        .inner
                        .runtime()?
                        .request(json!({"type":"set_auto_compaction","enabled":enabled}))
                        .await
                    {
                        Ok(_) => {
                            self.inner.state.lock().unwrap().native["autoCompactionEnabled"] =
                                json!(enabled);
                            self.inner
                                .out_of_band_message(format!(
                                    "Auto-compaction {}.",
                                    if enabled { "enabled" } else { "disabled" }
                                ))
                                .await?;
                        }
                        Err(error) => {
                            self.inner
                                .out_of_band_message(format!(
                                    "[Error] Failed to set auto-compaction: {error}"
                                ))
                                .await?
                        }
                    }
                }
                Command::OmpControl => self.command(&name, &args).await?,
                Command::Prompt(behavior) => {
                    if let Some((name, nested_args)) = omp_controls::slash(&args) {
                        if omp_controls::reload_name(name).is_some() {
                            bail!("Use OMP reload commands on their own, not as queued messages.");
                        }
                        if omp_controls::side_command(name, nested_args) {
                            bail!("Use /{name} on its own, not as a queued message.");
                        }
                    }
                    let turn = self.inner.state.lock().unwrap().active.clone();
                    if turn.is_none() {
                        self.prompt(json!(args), json!({}), Some(behavior)).await?;
                    } else if behavior == "steer" {
                        let result = self
                            .steer_active_turn(json!(args), json!({"expectedTurnId":turn}))
                            .await?;
                        ensure!(
                            result["status"] == "accepted",
                            "OMP turn ended before steering"
                        );
                    } else {
                        let _gate = self.inner.lock_operation().await?;
                        self.inner
                            .runtime()?
                            .request(json!({"type":"follow_up","message":args}))
                            .await?;
                    }
                }
            }
            Ok(())
        }))
    }
    fn prepare_running_command(
        self: Arc<Self>,
        prompt: &Value,
    ) -> Option<futures_util::future::BoxFuture<'static, Result<()>>> {
        if self.inner.spec.family != "omp" {
            return None;
        }
        let (name, args) = omp_controls::operator_slash(prompt)?;
        let standalone = omp_controls::standalone(prompt);
        let (name, args) = (name.to_owned(), args.to_owned());
        Some(Box::pin(async move {
            ensure!(standalone, "Use /{name} without attachments.");
            self.inner.running_builtin(&name, &args).await
        }))
    }
    fn out_of_band_requires_order(&self, prompt: &Value) -> bool {
        if self.inner.spec.family != "omp" {
            return false;
        }
        omp_controls::operator_slash(prompt).is_some_and(|(name, args)| {
            // These commands change the context, model or delivery of
            // the very next prompt. Never acknowledge ahead of the RPC.
            omp_controls::reload_name(name).is_some()
                || omp_controls::todo_edit(name, args)
                || name.eq_ignore_ascii_case("queue")
                || omp_controls::side_command(name, args)
                || if args.is_empty() {
                    name.eq_ignore_ascii_case("clear")
                        || name.eq_ignore_ascii_case("compact-cancel")
                        || name.eq_ignore_ascii_case("next-model")
                        || name.eq_ignore_ascii_case("next-thinking")
                } else {
                    name.eq_ignore_ascii_case("steer") || name.eq_ignore_ascii_case("follow-up")
                }
        })
    }
}

#[cfg(test)]
mod maintenance_tests {
    use super::*;

    #[test]
    fn quiet_roster_is_checked_four_times_per_minute_instead_of_twenty() {
        let start = Instant::now();
        let mut roster = RpcPoll::new(
            RpcPollKind::Roster {
                generation: 1,
                prompt_epoch: 1,
                child_epoch: 1,
            },
            start,
        );
        let mut checks = Vec::new();
        while roster.due <= start + Duration::from_secs(60) {
            checks.push((roster.due - start).as_secs());
            roster.advance(roster.due);
        }
        assert_eq!(checks, [3, 9, 21, 45]);
        assert_eq!(roster.due - start, Duration::from_secs(69));

        let mut usage = RpcPoll::new(RpcPollKind::Usage, start);
        for second in (3..=60).step_by(3) {
            assert_eq!(usage.due - start, Duration::from_secs(second));
            usage.advance(usage.due);
        }
    }

    #[test]
    fn settle_fallback_checks_fourteen_instead_of_three_hundred_one_times_in_thirty_seconds() {
        let mut elapsed = Duration::ZERO;
        let mut delay = FIRST_SETTLE_RETRY;
        let mut checks = 0;
        while elapsed <= Duration::from_secs(30) {
            checks += 1;
            elapsed += delay;
            delay = next_settle_retry(delay);
        }
        assert_eq!(checks, 14); // 0, 0.1, 0.3, 0.7, 1.5, 3.1, then every 3 s.
    }
}

#[cfg(test)]
mod message_update_tests {
    use super::*;

    #[test]
    fn omp_unload_requires_settled_runtime_and_resumable_adapter() {
        let ready = json!({"isStreaming":false,"isCompacting":false,"queuedMessageCount":0,
            "hasPendingAsyncWork":false,"isSettled":true});
        assert_eq!(
            runtime_unload_readiness(&ready, false, true),
            UnloadReadiness::Ready
        );
        assert_eq!(
            runtime_unload_readiness(&ready, true, true),
            UnloadReadiness::Busy
        );
        assert_eq!(
            runtime_unload_readiness(&ready, false, false),
            UnloadReadiness::Unknown
        );
        let mut planning = ready.clone();
        planning["planModeEnabled"] = json!(true);
        assert_eq!(
            runtime_unload_readiness(&planning, false, true),
            UnloadReadiness::Busy
        );
        for (field, busy) in [
            ("isStreaming", json!(true)),
            ("isCompacting", json!(true)),
            ("queuedMessageCount", json!(1)),
            ("hasPendingAsyncWork", json!(true)),
            ("isSettled", json!(false)),
        ] {
            let mut native = ready.clone();
            native[field] = busy;
            assert_eq!(
                runtime_unload_readiness(&native, false, true),
                UnloadReadiness::Busy
            );
            native.as_object_mut().unwrap().remove(field);
            assert_eq!(
                runtime_unload_readiness(&native, false, true),
                UnloadReadiness::Unknown
            );
        }
    }

    #[test]
    fn omp_delta_negotiation_requires_echo_and_preserves_full_snapshot_output() {
        for (reply, expected) in [
            (json!({"events":null,"messageUpdates":"delta"}), true),
            (json!({"events":null,"messageUpdates":"full"}), false),
            (json!({"events":null}), false),
        ] {
            let delta = delta_updates_supported(Ok(reply)).unwrap();
            assert_eq!(delta, expected);
            let mut mapper = Mapper::new("omp", "omp");
            mapper.begin_turn("turn");
            mapper.map(&json!({"type":"message_start","messageId":"msg-2","message":{"role":"assistant","content":[]}}));
            let mut events = Vec::new();
            for (fragment, snapshot) in [("원", "원본"), ("본", "원본"), ("🙂", "원본🙂")]
            {
                let mut frame = json!({"type":"message_update","messageId":"msg-2",
                    "message":{"role":"assistant"},
                    "assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":fragment}});
                if !delta {
                    frame["message"]["content"] = json!([{"type":"text","text":snapshot}]);
                }
                events.extend(mapper.map(&frame));
            }
            events.extend(mapper.map(&json!({"type":"message_end","messageId":"msg-2",
                "message":{"role":"assistant","content":[{"type":"text","text":"원본🙂 끝"}]}})));
            let text: String = events
                .iter()
                .filter_map(|event| event["item"]["text"].as_str())
                .collect();
            assert_eq!(text, "원본🙂 끝");
            assert!(
                events
                    .iter()
                    .all(|event| event["item"]["type"] == "assistant_message")
            );
        }
    }

    #[test]
    fn omp_delta_negotiation_distinguishes_old_commands_from_failures() {
        assert!(
            !delta_updates_supported(Err(CommandError(
                "Unknown command: set_event_filter".into()
            )
            .into()))
            .unwrap()
        );
        for result in [
            Err(CommandError("Permission denied for set_event_filter".into()).into()),
            Err(anyhow!("JSONL request timed out")),
            Ok(json!({"messageUpdates":null})),
            Ok(json!({"messageUpdates":"unexpected"})),
        ] {
            assert!(delta_updates_supported(result).is_err());
        }
    }
}

#[cfg(all(test, unix))]
mod resume_tests {
    use super::*;
    use psess_client::process::CommandSpec;

    async fn fixture(before: &Value, after: &Value) -> (Arc<Transport>, mpsc::Receiver<Value>) {
        let script = format!(
            r#"
            state='{before}'
            printf '%s\n' '{{"type":"ready"}}'
            while IFS= read -r request; do
                id=${{request#*'"id":"'}}
                id=${{id%%'"'*}}
                case "$request" in
                    *'"type":"get_state"'*)
                        printf '{{"type":"response","success":true,"id":"%s","data":%s}}\n' "$id" "$state"
                        ;;
                    *'"type":"get_available_models"'*)
                        printf '{{"type":"response","success":true,"id":"%s","data":{{"models":[]}}}}\n' "$id"
                        ;;
                    *'"type":"set_model"'*)
                        case "$request" in *'"provider":"native"'*) ;; *) exit 1 ;; esac
                        case "$request" in *'"modelId":"router/model:free"'*) ;; *) exit 1 ;; esac
                        [ "$id" = req_2 ] || exit 1
                        state='{after}'
                        printf '{{"type":"response","success":true,"id":"%s"}}\n' "$id"
                        ;;
                    *) exit 1 ;;
                esac
            done
            "#
        );
        Transport::spawn(
            CommandSpec {
                program: "/bin/sh".into(),
                args: vec!["-c".into(), script],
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

    #[test]
    fn omp_draft_cannot_redirect_to_existing_messages_or_a_different_profile() {
        let request = OmpResume {
            file: "/profile/a/old.jsonl",
            draft: true,
            session_id: "same".to_owned(),
            model: None,
        };
        let mut state =
            json!({"sessionFile":"/profile/a/new.jsonl","sessionId":"same","messageCount":0});
        request.verify(&state).unwrap();
        for (key, value) in [
            ("messageCount", json!(1)),
            ("sessionId", json!("other")),
            ("sessionFile", json!("/profile/b/new.jsonl")),
        ] {
            let old = std::mem::replace(&mut state[key], value);
            assert!(request.verify(&state).is_err(), "{key}");
            state[key] = old;
        }
    }

    #[test]
    fn omp_fresh_worker_cannot_silently_substitute_a_different_model() {
        let state = json!({"model":{"provider":"company","id":"router/model:free"}});
        assert!(
            verify_omp_selection(&state, &json!({"model":"company/router/model:free"})).is_ok()
        );
        assert!(verify_omp_selection(&state, &json!({"model":"company/router/model"})).is_err());
        assert!(verify_omp_selection(&state, &json!({"model":"other/router/model:free"})).is_err());
        assert!(verify_omp_selection(&state, &json!({"model":"@smol"})).is_ok());
    }

    #[tokio::test]
    async fn omp_resume_requires_exact_state_before_and_after_recording_model() {
        let model = ExplicitModel {
            selector: "native/router/model:free",
            provider: "native",
            model_id: "router/model:free",
        };
        let expected = json!({
            "sessionFile": "/fixture/original.jsonl",
            "sessionId": "original-id",
            "model": {"provider": model.provider, "id": model.model_id},
        });
        let mut resume = OmpResume {
            file: expected["sessionFile"].as_str().unwrap(),
            draft: false,
            session_id: expected["sessionId"].as_str().unwrap().into(),
            model: None,
        };
        let mut adjacent_model = expected.clone();
        adjacent_model["model"]["id"] = json!("router/model");
        let mut another_provider = expected.clone();
        another_provider["model"]["provider"] = json!("another-provider");
        let mut another_file = expected.clone();
        another_file["sessionFile"] = json!("/fixture/continuation.jsonl");
        let mut another_id = expected.clone();
        another_id["sessionId"] = json!("fork-id");

        for wrong in [&another_file, &another_id] {
            let (runtime, _events) = fixture(wrong, &expected).await;
            runtime.negotiate(Duration::from_secs(2)).await.unwrap();
            let error = initialized_state(&runtime, &Value::Null, true, true, Some(&resume))
                .await
                .unwrap_err();
            runtime.close().await.unwrap();
            assert!(error.to_string().contains("original session file and id"));
        }

        let (runtime, _events) = fixture(&another_provider, &expected).await;
        runtime.negotiate(Duration::from_secs(2)).await.unwrap();
        let config = json!({"model":model.selector});
        let error = initialized_state(&runtime, &config, true, true, Some(&resume))
            .await
            .unwrap_err();
        runtime.close().await.unwrap();
        assert!(error.is::<super::super::SavedModelUnavailable>());

        resume.model = Some(model);
        for (before, after, error) in [
            (&expected, &expected, None),
            (&adjacent_model, &expected, Some("exact requested model")),
            (&another_provider, &expected, Some("exact requested model")),
            (
                &another_file,
                &expected,
                Some("original session file and id"),
            ),
            (&another_id, &expected, Some("original session file and id")),
            (&expected, &adjacent_model, Some("exact requested model")),
            (
                &expected,
                &another_file,
                Some("original session file and id"),
            ),
        ] {
            let (runtime, _events) = fixture(before, after).await;
            runtime.negotiate(Duration::from_secs(2)).await.unwrap();
            let result = initialized_state(&runtime, &Value::Null, true, true, Some(&resume)).await;
            runtime.close().await.unwrap();
            if let Some(error) = error {
                assert!(result.unwrap_err().to_string().contains(error));
            } else {
                assert_eq!(result.unwrap(), (expected.clone(), None));
            }
        }
    }
}
