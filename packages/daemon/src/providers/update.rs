//! Daemon-owned tool updates. The wire never supplies a command, argument, or environment.
mod output;

use super::{api::ProviderSpec, pi_omp::omp_update_command, registry::ProviderEntry};
use crate::{agent::admission::WorkGuard, state::AppState, transport::RequestContext};
use chrono::{SecondsFormat, Utc};
use output::{Output, Signals};
use psess_client::process::{self, CommandSpec, ManagedProcess};
use semver::Version;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
const UPDATE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
const UNAVAILABLE: RpcError = RpcError(
    "unsupported",
    "Provider tool updates are not supported here",
);
const DENIED: RpcError = RpcError(
    "permission_denied",
    "Provider tool updates require daemon.manage on a non-routed owner session",
);
const INVALID: RpcError = RpcError("invalid_request", "Invalid provider update request");
const BUSY: RpcError = RpcError(
    "busy",
    "Another operation is using this provider executable",
);

#[derive(Clone, Copy)]
struct RpcError(&'static str, &'static str);

#[derive(Clone, Copy, Default, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum State {
    #[default]
    Unknown,
    Checking,
    Current,
    Available,
    Updating,
    Updated,
    Failed,
    External,
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Update {
    state: State,
    installed_version: Option<String>,
    latest_version: Option<String>,
    checked_at: Option<String>,
    active_sessions: usize,
    detail: Option<String>,
    log: VecDeque<String>,
}

#[derive(Clone, Copy)]
enum Operation {
    Status,
    Run(Action),
    Cancel,
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Check,
    Start,
}

// OMP v19.4.11, packages/coding-agent/src/cli/update-cli.ts. Other tools
// require independently verified check-only and update commands.
#[derive(Clone, Copy)]
enum Updater {
    Omp,
}

impl Updater {
    fn for_family(family: &str) -> Option<Self> {
        match family {
            "omp" => Some(Self::Omp),
            _ => None,
        }
    }

    fn args(self, action: Action) -> &'static [&'static str] {
        match (self, action) {
            (Self::Omp, Action::Check) => &["update", "--check"],
            (Self::Omp, Action::Start) => &["update"],
        }
    }
}

pub(super) fn supported(
    family: &str,
    enabled: bool,
    own_profile_command: bool,
    options: &Value,
) -> bool {
    let mode = options["toolUpdate"].as_str();
    enabled
        && Updater::for_family(family).is_some()
        && mode != Some("off")
        && (!own_profile_command || mode == Some("self"))
}

#[derive(Default)]
pub(super) struct UpdateBroker {
    inner: Arc<Broker>,
}

#[derive(Default)]
struct Broker {
    slots: Mutex<HashMap<String, Slot>>,
    shutdown: CancellationToken,
    tasks: TaskTracker,
}

struct Slot {
    entry: Weak<ProviderEntry>,
    update: Update,
    running: Option<Arc<Running>>,
}

struct Executable {
    launcher: PathBuf,
    target: PathBuf,
    update_target: PathBuf,
}

impl Executable {
    fn overlaps(&self, other: &Self) -> bool {
        let other_paths = [&other.launcher, &other.target, &other.update_target];
        [&self.launcher, &self.target, &self.update_target]
            .into_iter()
            .any(|path| other_paths.contains(&path))
    }
}

struct Running {
    action: Action,
    executable: Executable,
    cancel: CancellationToken,
    closed: CancellationToken,
    output: Mutex<Output>,
}

impl Slot {
    fn is_for(&self, entry: &Arc<ProviderEntry>) -> bool {
        self.entry.ptr_eq(&Arc::downgrade(entry))
    }

    fn snapshot(&self) -> Update {
        let mut update = self.update.clone();
        if update.state == State::Updating
            && let Some(run) = &self.running
        {
            let output = run.output.lock().unwrap();
            update.detail = output.log.back().cloned();
            update.log = output.log.clone();
        }
        update
    }
}

impl UpdateBroker {
    pub(super) async fn handle(
        &self,
        app: &Weak<AppState>,
        context: &RequestContext,
        message: &Value,
    ) -> anyhow::Result<()> {
        let Some(id) = message["requestId"].as_str() else {
            return context
                .protocol_failure(message, "invalid_request", INVALID.1)
                .await;
        };
        let provider = message["provider"].as_str().unwrap_or_default();
        let result = self.request(app, context, message, provider).await;
        let mut payload = json!({"requestId":id,"provider":provider,"update":null,"error":null});
        match result {
            Ok(update) if authorized(context) => payload["update"] = json!(update),
            Ok(_) => payload["error"] = json!({"code":DENIED.0,"message":DENIED.1}),
            Err(RpcError(code, message)) => {
                payload["error"] = json!({"code":code,"message":message})
            }
        }
        context
            .send(json!({"type":"provider_update_response","payload":payload}))
            .await
    }

    async fn request(
        &self,
        app: &Weak<AppState>,
        context: &RequestContext,
        message: &Value,
        provider: &str,
    ) -> Result<Update, RpcError> {
        if !authorized(context) {
            return Err(DENIED);
        }
        let operation = decode(message)?;
        let app = app.upgrade().ok_or(UNAVAILABLE)?;
        let entry = app.providers.entry(provider).map_err(|_| UNAVAILABLE)?;
        if !entry.update_supported {
            return Err(UNAVAILABLE);
        }
        let mut update = match operation {
            Operation::Status => self.status(&entry),
            Operation::Cancel => self.cancel(&entry).await,
            Operation::Run(action) => self.begin(&app, entry.clone(), action)?,
        };
        update.active_sessions = app.agents.active_provider_sessions(provider).await;
        Ok(update)
    }

    fn status(&self, entry: &Arc<ProviderEntry>) -> Update {
        self.inner
            .slots
            .lock()
            .unwrap()
            .get(&entry.spec.id)
            .filter(|slot| slot.is_for(entry))
            .map_or_else(Update::default, Slot::snapshot)
    }

    async fn cancel(&self, entry: &Arc<ProviderEntry>) -> Update {
        let run = self
            .inner
            .slots
            .lock()
            .unwrap()
            .get(&entry.spec.id)
            .and_then(|slot| slot.running.clone());
        if let Some(run) = run {
            run.cancel.cancel();
            run.closed.cancelled().await;
        }
        self.status(entry)
    }

    fn begin(
        &self,
        app: &Arc<AppState>,
        entry: Arc<ProviderEntry>,
        action: Action,
    ) -> Result<Update, RpcError> {
        let mut slots = self.inner.slots.lock().unwrap();
        if self.inner.shutdown.is_cancelled() || app.cancel.is_cancelled() {
            return Err(UNAVAILABLE);
        }
        if let Some(slot) = slots.get(&entry.spec.id)
            && let Some(run) = &slot.running
        {
            if action == Action::Check && run.action == action && slot.is_for(&entry) {
                return Ok(slot.snapshot());
            }
            return Err(BUSY);
        }
        let updater = Updater::for_family(&entry.spec.family).ok_or(UNAVAILABLE)?;
        let (mut command, executable) = resolve(updater, &entry.spec)?;
        if slots.values().any(|slot| {
            slot.running
                .as_ref()
                .is_some_and(|run| run.executable.overlaps(&executable))
        }) {
            return Err(BUSY);
        }
        let admission = app
            .agents
            .update_admission
            .enter()
            .map_err(|_| RpcError("busy", "The daemon is preparing to update"))?;
        slots.retain(|_, slot| slot.running.is_some() || slot.entry.strong_count() != 0);
        let slot = slots.entry(entry.spec.id.clone()).or_insert_with(|| Slot {
            entry: Weak::new(),
            update: Update::default(),
            running: None,
        });
        if !slot.is_for(&entry) {
            slot.entry = Arc::downgrade(&entry);
            slot.update = Update::default();
        }
        slot.update.state = match action {
            Action::Check => State::Checking,
            Action::Start => State::Updating,
        };
        slot.update.detail = None;
        slot.update.log.clear();
        let initial = slot.update.clone();
        command.args = updater
            .args(action)
            .iter()
            .map(|arg| (*arg).to_owned())
            .collect();
        let run = Arc::new(Running {
            action,
            executable,
            cancel: self.inner.shutdown.child_token(),
            closed: CancellationToken::new(),
            output: Mutex::new(Output::default()),
        });
        slot.running = Some(run.clone());
        self.inner.tasks.spawn(self.inner.clone().drive(
            Arc::downgrade(app),
            entry,
            run,
            command,
            admission,
        ));
        Ok(initial)
    }

    pub(super) async fn shutdown(&self) {
        {
            let _slots = self.inner.slots.lock().unwrap();
            self.inner.shutdown.cancel();
            self.inner.tasks.close();
        }
        self.inner.tasks.wait().await;
    }
}

impl Broker {
    async fn drive(
        self: Arc<Self>,
        app: Weak<AppState>,
        entry: Arc<ProviderEntry>,
        run: Arc<Running>,
        command: CommandSpec,
        admission: WorkGuard,
    ) {
        let Some(app_cancel) = app.upgrade().map(|app| app.cancel.clone()) else {
            run.cancel.cancel();
            self.finish(
                &entry.spec.id,
                &run,
                Completion::failure("Provider update cancelled"),
            );
            return;
        };
        let task = run.execute(command);
        tokio::pin!(task);
        let outcome = tokio::select! {
            biased;
            _ = app_cancel.cancelled() => { run.cancel.cancel(); task.await }
            outcome = &mut task => outcome,
        };
        let updated = outcome.state == State::Updated;
        self.finish(&entry.spec.id, &run, outcome);
        drop(admission);
        if updated && let Some(app) = app.upgrade() {
            tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => {},
                _ = app_cancel.cancelled() => {},
                result = app.providers.refresh_after_update(&entry) => {
                    if result.is_err() {
                        tracing::warn!(provider = %entry.spec.id, "Could not refresh provider after tool update");
                    }
                }
            }
        }
    }

    fn finish(&self, provider: &str, run: &Running, outcome: Completion) {
        let mut slots = self.slots.lock().unwrap();
        let slot = slots
            .get_mut(provider)
            .expect("running provider has a slot");
        slot.update.state = outcome.state;
        if let Some(version) = outcome.installed {
            slot.update.installed_version = Some(version.to_string());
        }
        if matches!(
            outcome.state,
            State::Current | State::Available | State::Updated | State::External
        ) {
            slot.update.latest_version = outcome.latest.map(|version| version.to_string());
            slot.update.checked_at = Some(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true));
        }
        slot.update.detail = outcome.detail;
        if matches!(outcome.state, State::Updated | State::Failed) {
            slot.update.log = std::mem::take(&mut run.output.lock().unwrap().log);
        }
        slot.running = None;
        run.closed.cancel();
    }
}

struct Completion {
    state: State,
    installed: Option<Version>,
    latest: Option<Version>,
    detail: Option<String>,
}

impl Completion {
    fn new(
        state: State,
        installed: Option<Version>,
        latest: Option<Version>,
        detail: Option<String>,
    ) -> Self {
        Self {
            state,
            installed,
            latest,
            detail,
        }
    }

    fn failure(reason: impl Into<String>) -> Self {
        Self::new(State::Failed, None, None, Some(reason.into()))
    }
}

impl Running {
    async fn execute(&self, command: CommandSpec) -> Completion {
        let deadline = Instant::now()
            + match self.action {
                Action::Check => CHECK_TIMEOUT,
                Action::Start => UPDATE_TIMEOUT,
            };
        let before = if self.action == Action::Start {
            probe(&command, deadline, &self.cancel).await
        } else {
            None
        };
        let status = self.run_command(&command, deadline).await;
        let signals = std::mem::take(&mut self.output.lock().unwrap().signals);
        let Signals {
            installed,
            latest,
            updated,
            current,
            external,
        } = signals;
        let before = installed.or(before);
        let status = match status {
            Ok(status) => status,
            Err(reason) => {
                return Completion::new(State::Failed, before, None, Some(reason.into()));
            }
        };
        if let Some(detail) = external {
            let installed = match before {
                Some(version) => Some(version),
                None => probe(&command, deadline, &self.cancel).await,
            };
            if let Some(reason) = interruption(&self.cancel, deadline) {
                return Completion::new(State::Failed, installed, None, Some(reason.into()));
            }
            return Completion::new(State::External, installed, None, Some(detail));
        }
        if status != 0 {
            let detail = self
                .output
                .lock()
                .unwrap()
                .log
                .back()
                .cloned()
                .unwrap_or_else(|| format!("Provider updater exited with status {status}"));
            return Completion::new(State::Failed, before, None, Some(detail));
        }
        if self.action == Action::Check {
            let installed = match before {
                Some(version) => Some(version),
                None => probe(&command, deadline, &self.cancel).await,
            };
            if let Some(reason) = interruption(&self.cancel, deadline) {
                return Completion::new(State::Failed, installed, None, Some(reason.into()));
            }
            if installed.is_some() {
                if latest.is_some() {
                    return Completion::new(State::Available, installed, latest, None);
                }
                if current {
                    return Completion::new(State::Current, installed, None, None);
                }
            }
            return Completion::new(
                State::Failed,
                installed,
                None,
                Some("Could not read the provider's update check result".into()),
            );
        }
        let after = probe(&command, deadline, &self.cancel).await;
        if let Some(reason) = interruption(&self.cancel, deadline) {
            return Completion::new(State::Failed, after.or(before), None, Some(reason.into()));
        }
        if let Some(after) = after {
            if updated.as_ref() == Some(&after)
                || before.as_ref().is_some_and(|before| *before != after)
            {
                let latest = latest.unwrap_or_else(|| after.clone());
                return Completion::new(State::Updated, Some(after), Some(latest), None);
            }
            if current {
                return Completion::new(State::Current, Some(after), None, None);
            }
        }
        Completion::new(
            State::Failed,
            before,
            None,
            Some("Could not verify an updated provider executable".into()),
        )
    }

    async fn run_command(
        &self,
        command: &CommandSpec,
        deadline: Instant,
    ) -> Result<i32, &'static str> {
        if let Some(reason) = interruption(&self.cancel, deadline) {
            return Err(reason);
        }
        let (process, stdout, stderr) = ManagedProcess::spawn_with_null_stdin(command.clone())
            .await
            .map_err(|_| "Could not start the provider updater")?;
        let filter = output::Filter::new(&command.env);
        let result = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err("Provider update cancelled"),
            _ = tokio::time::sleep_until(deadline) => Err("Provider updater timed out"),
            result = async {
                let (status, (), ()) = tokio::try_join!(
                    async { process.wait().await.map_err(|_| "Could not wait for the provider updater") },
                    output::read(stdout, &filter, &self.output),
                    output::read(stderr, &filter, &self.output),
                )?;
                Ok(status)
            } => result,
        };
        if result.is_err() && process.terminate(Duration::ZERO).await.is_err() {
            tracing::warn!("Provider updater tree cleanup did not finish in time");
            // Do not release executable exclusivity until the owner reports exit.
            let _ = process.wait().await;
        }
        result
    }
}

fn interruption(cancel: &CancellationToken, deadline: Instant) -> Option<&'static str> {
    if cancel.is_cancelled() {
        Some("Provider update cancelled")
    } else if Instant::now() >= deadline {
        Some("Provider updater timed out")
    } else {
        None
    }
}

async fn probe(
    command: &CommandSpec,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Option<Version> {
    let time = VERSION_TIMEOUT.min(deadline.saturating_duration_since(Instant::now()));
    if time.is_zero() || cancel.is_cancelled() {
        return None;
    }
    let command = CommandSpec {
        program: command.program.clone(),
        args: vec!["--version".into()],
        cwd: command.cwd.clone(),
        env: command.env.clone(),
        clear_env: command.clear_env,
    };
    let result = process::run(command, 4096, time, cancel.clone())
        .await
        .ok()?;
    if result.status != 0 {
        return None;
    }
    output::version(&output::plain(&String::from_utf8_lossy(&result.stdout)))
        .or_else(|| output::version(&output::plain(&result.stderr)))
}

fn resolve(updater: Updater, spec: &ProviderSpec) -> Result<(CommandSpec, Executable), RpcError> {
    let mut command = match updater {
        Updater::Omp => omp_update_command(spec),
    };
    let cwd = std::env::current_dir().map_err(|_| UNAVAILABLE)?;
    let path_key = if cfg!(windows) && !command.env.contains_key("PATH") {
        "Path"
    } else {
        "PATH"
    };
    let path = command
        .env
        .get(path_key)
        .map(String::as_str)
        .unwrap_or_default();
    let launcher = which::which_in(&command.program, Some(path), &cwd).map_err(|_| UNAVAILABLE)?;
    if cfg!(windows)
        && !launcher
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return Err(UNAVAILABLE);
    }
    let target = launcher.canonicalize().map_err(|_| UNAVAILABLE)?;
    // OMP resolves its own install target through PATH, even when invoked by
    // absolute path. Pin that lookup to this install, not another omp in PATH.
    let omp_on_path = |path: &std::ffi::OsStr| {
        let candidate = which::which_in("omp", Some(path), &cwd).ok()?;
        (candidate.canonicalize().ok().as_ref() == Some(&target)).then_some(candidate)
    };
    let update_target = if let Some(candidate) = omp_on_path(path.as_ref()) {
        candidate
    } else {
        let directory = launcher.parent().ok_or(UNAVAILABLE)?;
        let pinned = std::env::join_paths(
            std::iter::once(directory.to_path_buf()).chain(std::env::split_paths(path)),
        )
        .map_err(|_| UNAVAILABLE)?;
        let candidate = omp_on_path(&pinned).ok_or(RpcError(
            "unsupported",
            "OMP must resolve to this executable as omp on the provider's PATH",
        ))?;
        command.env.insert(
            path_key.into(),
            pinned.into_string().map_err(|_| UNAVAILABLE)?,
        );
        candidate
    };
    command.program = launcher.to_str().ok_or(UNAVAILABLE)?.to_owned();
    Ok((
        command,
        Executable {
            launcher,
            target,
            update_target,
        },
    ))
}

fn authorized(context: &RequestContext) -> bool {
    context.request().is_some()
        && context.is_live()
        && !context.is_routed()
        && !context.is_host_channel()
        && context.principal()["kind"] == "owner"
        && context.allows("daemon.manage")
}

fn decode(message: &Value) -> Result<Operation, RpcError> {
    if message.as_object().is_none_or(|fields| fields.len() != 4)
        || message["type"] != "provider_update_request"
        || !message["requestId"].is_string()
        || !message["provider"].is_string()
    {
        return Err(INVALID);
    }
    match message["operation"].as_str() {
        Some("status") => Ok(Operation::Status),
        Some("check") => Ok(Operation::Run(Action::Check)),
        Some("start") => Ok(Operation::Run(Action::Start)),
        Some("cancel") => Ok(Operation::Cancel),
        _ => Err(INVALID),
    }
}

#[cfg(test)]
mod tests;
