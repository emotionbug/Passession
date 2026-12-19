//! Source-owned, model-free OMP provider setup. Only config supplies the child
//! command; the wire can select a provider, inspect a step, answer it, or cancel.
use crate::{
    state::AppState,
    transport::{RequestContext, has_capability},
};
use psess_client::process::{CommandSpec, ManagedProcess};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    sync::mpsc,
    time::Instant,
};
use tokio_util::{
    sync::CancellationToken,
    task::{AbortOnDropHandle, TaskTracker},
};
use uuid::Uuid;
use zeroize::Zeroizing;

const MAX_SESSIONS: usize = 8;
const MAX_STEPS: usize = 64;
const MAX_LINE: usize = 64 * 1024;
const IDLE: Duration = Duration::from_secs(120);
const LIFETIME: Duration = Duration::from_secs(900);
const TERMINAL_RETENTION: Duration = Duration::from_secs(60);
const GONE: &str = "Provider setup is no longer active";
const UNAVAILABLE: &str = "Setup is not available for this provider";
const DENIED: &str = "Provider setup requires a directly connected authenticated owner";
const UI_VERSION_ENV: &str = "PASSESSION_SETUP_UI_VERSION";
const UI_V2_CAPABILITY: &str = "provider_setup_ui_v2";
type RequestResult<T> = Result<T, &'static str>;

#[derive(Default)]
pub(super) struct SetupBroker {
    inner: Arc<Broker>,
}

#[derive(Default)]
struct Broker {
    sessions: Mutex<HashMap<Uuid, Arc<Session>>>,
    shutdown: CancellationToken,
    workers: TaskTracker,
}

struct Session {
    source: RequestContext,
    provider: String,
    enabled: Box<dyn Fn() -> bool + Send + Sync>,
    expires: Instant,
    state: Mutex<State>,
    answers: mpsc::Sender<Zeroizing<Vec<u8>>>,
    cancel: CancellationToken,
    closed: CancellationToken,
}

struct State {
    step: Option<Arc<Step>>,
    touched: Instant,
}

#[derive(Serialize)]
struct Answer<'a> {
    id: &'a str,
    value: &'a str,
}

impl SetupBroker {
    pub(super) async fn handle(
        &self,
        app: &Weak<AppState>,
        context: &RequestContext,
        message: &Value,
    ) -> anyhow::Result<()> {
        let Some(request_id) = message["requestId"].as_str().filter(|id| text(id, 128)) else {
            return context
                .protocol_failure(
                    &Value::Null,
                    "invalid_message",
                    "Invalid provider setup request ID",
                )
                .await;
        };
        let mut setup_id = decode_id(&message["setupId"]);
        let result = if context.request().is_none()
            || !context.allows_interactive_owner_management()
        {
            Err(DENIED)
        } else {
            match decode(message) {
                Ok((provider, Operation::Start)) => {
                    self.start_configured(app, context, provider).map(|id| {
                        setup_id = Some(id);
                        None
                    })
                }
                Ok((provider, Operation::Poll(id))) => self
                    .owned(context, provider, id)
                    .and_then(|session| session.poll()),
                Ok((provider, Operation::Answer(id, step, value))) => self
                    .owned(context, provider, id)
                    .and_then(|session| session.answer(step, value))
                    .map(|()| None),
                Ok((provider, Operation::Cancel(id))) => match self.owned(context, provider, id) {
                    Ok(session) => {
                        session.cancel.cancel();
                        session.closed.cancelled().await;
                        Ok(None)
                    }
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            }
        };
        let mut payload = json!({"requestId":request_id,"setupId":setup_id,"step":null});
        match result {
            Ok(step) if context.allows_interactive_owner_management() => {
                if let Some(step) = step {
                    let v2 = has_capability(context.capabilities(), UI_V2_CAPABILITY);
                    payload["step"] = step.wire(v2);
                }
            }
            Ok(_) => payload["error"] = json!(DENIED),
            Err(error) => payload["error"] = json!(error),
        }
        context
            .send(json!({"type":"provider_setup_response","payload":payload}))
            .await
    }

    fn start_configured(
        &self,
        app: &Weak<AppState>,
        context: &RequestContext,
        provider: &str,
    ) -> RequestResult<Uuid> {
        let live = app.upgrade().ok_or(GONE)?;
        let entry = live.providers.entry(provider).map_err(|_| UNAVAILABLE)?;
        if !entry.enabled || entry.spec.family != "omp" {
            return Err(UNAVAILABLE);
        }
        let command =
            super::pi_omp::omp_helper_command(&entry.spec, &live.user_home, "setupCommand")
                .map_err(|_| UNAVAILABLE)?
                .ok_or(UNAVAILABLE)?;
        let daemon = app.clone();
        let entry = Arc::downgrade(&entry);
        self.start(context, provider, command, move || {
            let Some(entry) = entry.upgrade() else {
                return false;
            };
            daemon.upgrade().is_some_and(|app| {
                !app.cancel.is_cancelled()
                    && app
                        .agents
                        .update_admission
                        .operation()
                        .is_ok_and(|active| active.is_none())
                    && app
                        .providers
                        .entry(&entry.spec.id)
                        .is_ok_and(|current| Arc::ptr_eq(&entry, &current))
            })
        })
    }

    fn start(
        &self,
        context: &RequestContext,
        provider: &str,
        command: CommandSpec,
        enabled: impl Fn() -> bool + Send + Sync + 'static,
    ) -> RequestResult<Uuid> {
        let mut sessions = self.inner.sessions.lock().unwrap();
        if self.inner.shutdown.is_cancelled()
            || !enabled()
            || !context.allows_interactive_owner_management()
        {
            return Err(GONE);
        }
        if sessions.values().any(|session| {
            session.provider == provider && !session.state.lock().unwrap().terminal()
        }) {
            return Err("Provider setup is already in progress");
        }
        if sessions.len() >= MAX_SESSIONS {
            return Err("Too many provider setups are active");
        }
        let id = Uuid::new_v4();
        let now = Instant::now();
        let (answers, receiver) = mpsc::channel(1);
        let session = Arc::new(Session {
            source: RequestContext::from_source(context.source.clone()),
            provider: provider.to_owned(),
            enabled: Box::new(enabled),
            expires: now + LIFETIME,
            state: Mutex::new(State {
                step: None,
                touched: now,
            }),
            answers,
            cancel: CancellationToken::new(),
            closed: CancellationToken::new(),
        });
        sessions.insert(id, session.clone());
        let broker = self.inner.clone();
        self.inner.workers.spawn(async move {
            session.run(command, receiver, &broker.shutdown).await;
            broker.sessions.lock().unwrap().remove(&id);
            session.closed.cancel();
        });
        Ok(id)
    }

    fn owned(
        &self,
        context: &RequestContext,
        provider: &str,
        id: Uuid,
    ) -> RequestResult<Arc<Session>> {
        if !context.allows_interactive_owner_management() {
            return Err(DENIED);
        }
        self.inner
            .sessions
            .lock()
            .unwrap()
            .get(&id)
            .filter(|session| {
                session.provider == provider && Arc::ptr_eq(&session.source.source, &context.source)
            })
            .cloned()
            .ok_or(GONE)
    }

    pub(super) async fn shutdown(&self) {
        {
            // Close admission under the same lock as registry insertion/task start.
            let _sessions = self.inner.sessions.lock().unwrap();
            self.inner.shutdown.cancel();
            self.inner.workers.close();
        }
        self.inner.workers.wait().await;
    }
}

impl State {
    fn terminal(&self) -> bool {
        self.step.as_deref().is_some_and(Step::terminal)
    }
}

impl Session {
    fn valid(&self, state: &State, now: Instant) -> bool {
        !self.cancel.is_cancelled()
            && now < self.expires
            && now.duration_since(state.touched) < IDLE
            && self.source.allows_interactive_owner_management()
            && (self.enabled)()
    }

    fn poll(&self) -> RequestResult<Option<Arc<Step>>> {
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        if !self.valid(&state, now) {
            return Err(GONE);
        }
        state.touched = now;
        Ok(state.step.clone())
    }

    fn answer(&self, id: &str, value: &str) -> RequestResult<()> {
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        if !self.valid(&state, now) {
            return Err(GONE);
        }
        let Some(step) = &state.step else {
            return Err("Provider setup is not awaiting an answer");
        };
        if step.id() != id || !step.accepts(value) {
            return Err("Answer does not match the current provider setup step");
        }
        let mut bytes = Zeroizing::new(Vec::with_capacity(id.len() + value.len() + 21));
        serde_json::to_writer(&mut *bytes, &Answer { id, value }).map_err(|_| GONE)?;
        bytes.push(b'\n');
        self.answers.try_send(bytes).map_err(|_| GONE)?;
        state.step = None;
        state.touched = now;
        Ok(())
    }

    async fn invalidated(&self, shutdown: &CancellationToken) {
        let source = self.source.cancellation();
        let mut check = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                _ = self.cancel.cancelled() => return,
                _ = source.cancelled() => return,
                _ = check.tick() => if !self.valid(&self.state.lock().unwrap(), Instant::now()) { return; },
            }
        }
    }

    async fn run(
        &self,
        mut command: CommandSpec,
        answers: mpsc::Receiver<Zeroizing<Vec<u8>>>,
        shutdown: &CancellationToken,
    ) {
        if !self.valid(&self.state.lock().unwrap(), Instant::now()) {
            return;
        }
        // The broker's parser version, never a value from the requesting client.
        // Windows environment names are case-insensitive.
        #[cfg(windows)]
        command
            .env
            .retain(|key, _| !key.eq_ignore_ascii_case(UI_VERSION_ENV));
        command.env.insert(UI_VERSION_ENV.into(), "2".into());
        let invalidated = self.invalidated(shutdown);
        tokio::pin!(invalidated);
        let launched = tokio::select! {
            biased;
            _ = &mut invalidated => return,
            result = ManagedProcess::spawn_with_stderr(command) => result,
        };
        let terminal = if let Ok((process, stdout, mut stderr)) = launched {
            let discard = AbortOnDropHandle::new(tokio::spawn(async move {
                let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
            }));
            let terminal = tokio::select! {
                biased;
                _ = &mut invalidated => None,
                result = self.drive(&process, stdout, answers) => Some(result.unwrap_or_else(Step::failed)),
            };
            self.state.lock().unwrap().step = None;
            // Reap the existing process tree before releasing the provider slot.
            // Child exit errors and stderr never appear on the wire or in logs.
            let _ = process.terminate(Duration::ZERO).await;
            drop(discard);
            let Some(terminal) = terminal else {
                return;
            };
            terminal
        } else {
            Step::failed()
        };
        {
            let mut state = self.state.lock().unwrap();
            if shutdown.is_cancelled() || !self.valid(&state, Instant::now()) {
                return;
            }
            state.step = Some(Arc::new(terminal));
        }
        tokio::select! {
            _ = invalidated => {},
            _ = tokio::time::sleep(TERMINAL_RETENTION) => {},
        }
    }

    async fn drive(
        &self,
        process: &ManagedProcess,
        stdout: impl AsyncRead + Unpin,
        mut answers: mpsc::Receiver<Zeroizing<Vec<u8>>>,
    ) -> Option<Step> {
        let mut stdout = BufReader::new(stdout);
        let mut line = Vec::new();
        let mut ids = HashSet::new();
        let mut awaiting_answer = false;
        loop {
            tokio::select! {
                biased;
                output = read_step(&mut stdout, &mut line) => {
                    let mut step = output?;
                    if awaiting_answer || ids.len() == MAX_STEPS || !ids.insert(step.id().to_owned()) {
                        return None;
                    }
                    if step.terminal() {
                        step.sanitize_terminal();
                        return Some(step);
                    }
                    awaiting_answer = matches!(step, Step::Select { .. } | Step::Input { .. });
                    self.state.lock().unwrap().step = Some(Arc::new(step));
                }
                answer = answers.recv(), if awaiting_answer => {
                    let answer = answer?;
                    if !self.valid(&self.state.lock().unwrap(), Instant::now()) {
                        return None;
                    }
                    process.write_bytes(&answer).await.ok()?;
                    awaiting_answer = false;
                }
            }
        }
    }
}

async fn read_step(
    stdout: &mut BufReader<impl AsyncRead + Unpin>,
    line: &mut Vec<u8>,
) -> Option<Step> {
    // read_until preserves partial bytes if the answer branch wins. Take bounds
    // memory even if the helper writes an endless stream without a newline.
    let remaining = MAX_LINE + 1 - line.len();
    stdout
        .take(remaining as u64)
        .read_until(b'\n', line)
        .await
        .ok()?;
    if line.len() > MAX_LINE || line.last() != Some(&b'\n') {
        return None;
    }
    let step = serde_json::from_slice::<Step>(line).ok()?;
    line.clear();
    step.valid().then_some(step)
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
enum Step {
    Select {
        id: String,
        label: String,
        options: Vec<Choice>,
    },
    Input {
        id: String,
        label: String,
        #[serde(
            default,
            deserialize_with = "optional_metadata",
            skip_serializing_if = "Option::is_none"
        )]
        masked: Option<bool>,
    },
    Verify {
        id: String,
        label: String,
        #[serde(deserialize_with = "verification_url")]
        url: url::Url,
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        code: Option<String>,
    },
    Done {
        id: String,
        label: String,
        #[serde(
            default,
            rename = "refreshNeeded",
            skip_serializing_if = "std::ops::Not::not"
        )]
        refresh_needed: bool,
        #[serde(
            default,
            deserialize_with = "optional_reason",
            skip_serializing_if = "Option::is_none"
        )]
        reason: Option<Reason>,
    },
    Error {
        id: String,
        label: String,
        #[serde(
            default,
            deserialize_with = "optional_reason",
            skip_serializing_if = "Option::is_none"
        )]
        reason: Option<Reason>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    InvalidAccount,
    InvalidStartUrl,
    InvalidRegion,
    AccessDenied,
    Expired,
    TlsError,
    NetworkError,
    RequestTimeout,
    OidcRegistration,
    OidcDevice,
    OidcToken,
    NoProfiles,
    NoModels,
    RefreshFailed,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    value: String,
    label: String,
}

fn present<'de, D, T>(decoder: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(decoder).map(Some)
}

// Metadata is additive. An unrecognized value is absent, not a malformed step,
// and is never stored or forwarded as helper-provided text.
fn optional_metadata<'de, D, T>(decoder: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Metadata<T> {
        Known(T),
        Unknown(serde::de::IgnoredAny),
    }
    Ok(match Metadata::deserialize(decoder)? {
        Metadata::Known(value) => Some(value),
        Metadata::Unknown(_) => None,
    })
}

fn optional_reason<'de, D: serde::Deserializer<'de>>(
    decoder: D,
) -> Result<Option<Reason>, D::Error> {
    use serde::de::value::{Error, StrDeserializer};

    #[derive(Deserialize)]
    struct Code<'a>(#[serde(borrow)] Cow<'a, str>);

    // Decode only strings; serde's unit enums also accept externally tagged objects.
    Ok(optional_metadata(decoder)?
        .and_then(|Code(code)| Reason::deserialize(StrDeserializer::<Error>::new(&code)).ok()))
}

impl Step {
    fn id(&self) -> &str {
        match self {
            Self::Select { id, .. }
            | Self::Input { id, .. }
            | Self::Verify { id, .. }
            | Self::Done { id, .. }
            | Self::Error { id, .. } => id,
        }
    }

    fn valid(&self) -> bool {
        let label = match self {
            Self::Select { label, .. }
            | Self::Input { label, .. }
            | Self::Verify { label, .. }
            | Self::Done { label, .. }
            | Self::Error { label, .. } => label,
        };
        token(self.id())
            && text(label, 1024)
            && match self {
                Self::Select { options, .. } => {
                    let mut values = HashSet::with_capacity(options.len().min(32));
                    (1..=32).contains(&options.len())
                        && options.iter().all(|option| {
                            text(&option.value, 1024)
                                && text(&option.label, 1024)
                                && values.insert(&option.value)
                        })
                }
                Self::Verify { code, .. } => code.as_deref().is_none_or(|code| text(code, 128)),
                _ => true,
            }
    }

    fn accepts(&self, value: &str) -> bool {
        match self {
            Self::Input { .. } => true,
            Self::Select { options, .. } => options.iter().any(|choice| choice.value == value),
            _ => false,
        }
    }

    fn terminal(&self) -> bool {
        matches!(self, Self::Done { .. } | Self::Error { .. })
    }

    fn failed() -> Self {
        Self::Error {
            id: "error".into(),
            label: "Provider setup failed".into(),
            reason: None,
        }
    }

    fn sanitize_terminal(&mut self) {
        match self {
            Self::Done {
                label,
                refresh_needed,
                ..
            } => {
                *label = if *refresh_needed {
                    "Provider setup completed. Refresh models to continue."
                } else {
                    "Provider setup completed"
                }
                .into()
            }
            Self::Error { label, .. } => *label = "Provider setup failed".into(),
            _ => {}
        }
    }

    fn wire(&self, include_metadata: bool) -> Value {
        let mut step = json!(self);
        if !include_metadata {
            let field = match self {
                Self::Input { .. } => "masked",
                Self::Done { .. } | Self::Error { .. } => "reason",
                _ => return step,
            };
            step.as_object_mut()
                .expect("a setup step serializes as an object")
                .remove(field);
        }
        step
    }
}

// Check the raw authority before normalization, then keep the parsed URL so
// the wire representation always uses an ASCII host, including for IDNs.
fn verification_url<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<url::Url, D::Error> {
    #[derive(Deserialize)]
    struct RawUrl<'a>(#[serde(borrow)] Cow<'a, str>);

    let RawUrl(value) = RawUrl::deserialize(decoder)?;
    let invalid = || serde::de::Error::custom("Invalid provider verification URL");
    let authority = value
        .strip_prefix("https://")
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .ok_or_else(invalid)?;
    if !text(&value, 4096)
        || value.chars().any(|c| c.is_whitespace() || c == '\\')
        || authority.is_empty()
        || authority.contains('@')
    {
        return Err(invalid());
    }
    url::Url::parse(&value)
        .ok()
        .filter(url::Url::has_host)
        .ok_or_else(invalid)
}

fn text(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

fn token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b':'))
}

fn decode_id(value: &Value) -> Option<Uuid> {
    let value = value.as_str().filter(|value| value.len() == 36)?;
    Uuid::try_parse(value).ok()
}

enum Operation<'a> {
    Start,
    Poll(Uuid),
    Answer(Uuid, &'a str, &'a str),
    Cancel(Uuid),
}

fn decode(message: &Value) -> RequestResult<(&str, Operation<'_>)> {
    let provider = message["provider"]
        .as_str()
        .filter(|value| text(value, 128))
        .ok_or("Invalid provider")?;
    let fields = message.as_object().map_or(0, |object| object.len());
    let setup = || decode_id(&message["setupId"]).ok_or("Invalid provider setup ID");
    let operation = match (message["operation"].as_str(), fields) {
        (Some("start"), 4) => Operation::Start,
        (Some("poll"), 5) => Operation::Poll(setup()?),
        (Some("cancel"), 5) => Operation::Cancel(setup()?),
        (Some("answer"), 7) => Operation::Answer(
            setup()?,
            message["stepId"]
                .as_str()
                .filter(|value| token(value))
                .ok_or("Invalid provider setup step ID")?,
            message["value"]
                .as_str()
                .filter(|value| value.is_empty() || text(value, 4096))
                .ok_or("Invalid provider setup answer")?,
        ),
        _ => return Err("Invalid provider setup operation or fields"),
    };
    Ok((provider, operation))
}

#[cfg(test)]
mod tests;
