//! Non-UI runtime of the PSESS GUI.
//!
//! The native runtime runs on a dedicated core thread. In the browser it runs on the page
//! thread, driven by `GuiCore::turn` on GUI signals and timer ticks. In either case
//! [`CoreHandle`] enqueues commands and [`GuiCore`] stages events for budgeted UI dispatch.
mod connection;
mod error;
mod events;
mod host_config;
mod ids;
mod legacy;
mod protocol;
mod runtime;
mod storage;

#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc as std_mpsc;
use std::{
    collections::{BTreeMap, HashMap},
    ops::Deref,
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use serde_json::{Map, Value};
use tokio::sync::mpsc;

pub use error::CoreError;
pub use events::{EventStage, json_heap_bytes};
pub use host_config::{HostConfigInfo, inspect_host_config};
pub use protocol::{response_error, response_type_for};
#[cfg(not(target_arch = "wasm32"))]
pub use storage::NATIVE_DIR;

use events::EventQueue;
pub use psess_client::transport::http::HostHttpResponse;

pub type RequestId = String;

/// Immutable publication: large sections retain their identity between revisions.
#[derive(Clone, Debug, Default)]
pub struct CoreState {
    value: Value,
    pub prefs: Arc<Map<String, Value>>,
    pub layouts: Arc<BTreeMap<String, Value>>,
    pub directories: Arc<HashMap<u64, Arc<DirectorySnapshot>>>,
}

impl Deref for CoreState {
    type Target = Value;
    fn deref(&self) -> &Value {
        &self.value
    }
}

impl CoreState {
    pub fn new(value: Value) -> Self {
        Self {
            value,
            ..Self::default()
        }
    }

    /// Edits only the small sections of a locally owned state (for optimistic preferences).
    pub fn value_mut(&mut self) -> &mut Value {
        &mut self.value
    }

    pub fn directory(&self, host: &Value) -> Option<&DirectorySnapshot> {
        self.directories
            .get(&host.get("directoryKey")?.as_u64()?)
            .map(Arc::as_ref)
    }
}

#[derive(Clone, Debug, Default)]
pub struct DirectorySnapshot {
    pub revision: u64,
    pub cached_at: Option<String>,
    pub projects: Arc<Vec<Arc<Value>>>,
    pub workspaces: Arc<Vec<Arc<Value>>>,
    pub agents: DirectoryAgents,
}

const AGENT_PAGE_SIZE: usize = 32;
type AgentPage = Arc<Vec<Option<Arc<Value>>>>;

/// Insertion-ordered agent rows. A publication shares the spine and all pages. A mutation
/// copies one page and, when published, the spine (one pointer per 32 slots), not all rows.
#[derive(Clone, Debug, Default)]
pub struct DirectoryAgents {
    pages: Arc<Vec<AgentPage>>,
    order: Arc<()>,
    len: usize,
    slots: usize,
}

impl DirectoryAgents {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<Value>> {
        self.pages.iter().flat_map(|page| page.iter().flatten())
    }

    /// Physical slots survive replacements. Deletions leave holes, so these are not
    /// the dense positions returned by `iter().enumerate()`.
    pub fn indexed(&self) -> impl Iterator<Item = (usize, &Arc<Value>)> {
        self.pages.iter().enumerate().flat_map(|(page, rows)| {
            rows.iter().enumerate().filter_map(move |(index, row)| {
                Some((page * AGENT_PAGE_SIZE + index, row.as_ref()?))
            })
        })
    }

    /// Visits row replacements for snapshots with unchanged order, skipping shared pages.
    /// Returns false without visiting when insertion, removal or hydration changed the order.
    pub fn for_each_replacement(
        &self,
        old: &Self,
        mut visit: impl FnMut(usize, &Arc<Value>, &Arc<Value>),
    ) -> bool {
        if !Arc::ptr_eq(&self.order, &old.order) {
            return false;
        }
        if !Arc::ptr_eq(&self.pages, &old.pages) {
            for (page, (old, new)) in old.pages.iter().zip(self.pages.iter()).enumerate() {
                if Arc::ptr_eq(old, new) {
                    continue;
                }
                for (index, (old, new)) in old.iter().zip(new.iter()).enumerate() {
                    if let (Some(old), Some(new)) = (old, new)
                        && !Arc::ptr_eq(old, new)
                    {
                        visit(page * AGENT_PAGE_SIZE + index, old, new);
                    }
                }
            }
        }
        true
    }

    pub(crate) fn slots(&self) -> usize {
        self.slots
    }

    /// Read a slot from `indexed` on this snapshot or one with unchanged order.
    /// Panics for a removed or out-of-range slot.
    pub fn row_at(&self, slot: usize) -> &Arc<Value> {
        self.pages[slot / AGENT_PAGE_SIZE][slot % AGENT_PAGE_SIZE]
            .as_ref()
            .expect("indexed directory agent")
    }

    pub(crate) fn replace_at(&mut self, slot: usize, row: Arc<Value>) {
        *self.slot_mut(slot) = Some(row);
    }

    pub(crate) fn remove_at(&mut self, slot: usize) {
        *self.slot_mut(slot) = None;
        self.len -= 1;
        self.order = Arc::new(());
    }

    fn slot_mut(&mut self, slot: usize) -> &mut Option<Arc<Value>> {
        &mut Arc::make_mut(&mut Arc::make_mut(&mut self.pages)[slot / AGENT_PAGE_SIZE])
            [slot % AGENT_PAGE_SIZE]
    }

    pub(crate) fn push(&mut self, row: Arc<Value>) -> usize {
        self.order = Arc::new(());
        self.append(row)
    }

    fn append(&mut self, row: Arc<Value>) -> usize {
        let slot = self.slots;
        let pages = Arc::make_mut(&mut self.pages);
        if slot.is_multiple_of(AGENT_PAGE_SIZE) {
            pages.push(Arc::new(Vec::with_capacity(AGENT_PAGE_SIZE)));
        }
        Arc::make_mut(&mut pages[slot / AGENT_PAGE_SIZE]).push(Some(row));
        self.len += 1;
        self.slots += 1;
        slot
    }
}

impl FromIterator<Arc<Value>> for DirectoryAgents {
    fn from_iter<T: IntoIterator<Item = Arc<Value>>>(rows: T) -> Self {
        let mut agents = Self::default();
        for row in rows {
            agents.append(row);
        }
        agents
    }
}

/// Startup configuration supplied by the shell/platform layer.
#[derive(Clone, Debug)]
pub struct CoreConfig {
    /// The application's support directory. The core owns
    /// `state_dir/psess-native/` and `state_dir/shared_preferences.json`.
    /// In the browser, storage is scoped to the origin and this is not a filesystem path.
    pub state_dir: PathBuf,
    /// Daemon home used for desktop local-daemon discovery. `None` uses `$PSESS_HOME` or
    /// `~/.psess` on desktop and disables discovery on Android/iOS.
    #[cfg(not(target_arch = "wasm32"))]
    pub daemon_home: Option<PathBuf>,
    /// An endpoint that must be present as a saved host (development daemons).
    /// The browser ignores this value and uses the serving page's origin plus `/ws`.
    pub default_endpoint: Option<String>,
    /// Platform-protected encryption key for the embedded node. Normal hosts need no key store.
    #[cfg(not(target_arch = "wasm32"))]
    pub tailnet_key_store: Option<Arc<dyn psess_tailnet::KeyStore>>,
}

#[derive(Clone, Debug)]
pub enum CoreEvent {
    State {
        state: Arc<CoreState>,
    },
    Connected {
        host_id: String,
        server_info: Value,
    },
    Disconnected {
        host_id: String,
        error: Option<CoreError>,
    },
    HostEvent {
        host_id: String,
        event: Value,
    },
    /// Some replayable host updates were skipped. Refresh affected projections on the live link.
    HostResync {
        host_id: String,
    },
    Response {
        host_id: String,
        request_id: RequestId,
        result: Result<Value, CoreError>,
    },
    Error {
        host_id: Option<String>,
        error: CoreError,
    },
}

pub(crate) type OperationFuture = Pin<Box<dyn Future<Output = anyhow::Result<Value>> + Send>>;
pub(crate) type Operation =
    Box<dyn FnOnce(Arc<psess_client::DaemonClient>) -> OperationFuture + Send>;

pub(crate) enum Command {
    Tailnet {
        request_id: RequestId,
        message: Value,
    },
    HostHttp {
        host_id: String,
        request_id: RequestId,
        url: String,
        max_bytes: usize,
        reply: Option<tokio::sync::oneshot::Sender<Result<HostHttpResponse, CoreError>>>,
        cancel: tokio_util::sync::CancellationToken,
    },
    Request {
        host_id: String,
        generation: Option<u64>,
        request_id: RequestId,
        message: Value,
        response_type: String,
        timeout: Option<Duration>,
    },
    Observe {
        host_id: String,
        request_id: RequestId,
        message: Value,
        response_type: String,
    },
    Operation {
        host_id: String,
        request_id: RequestId,
        run: Operation,
    },
    Cancel {
        request_id: RequestId,
    },
    Notify {
        host_id: String,
        message: Value,
    },
    TerminalInput {
        host_id: String,
        subscription_id: String,
        data: Vec<u8>,
    },
    ConnectHost {
        config: Value,
    },
    DisconnectHost {
        host_id: String,
    },
    RemoveHost {
        host_id: String,
    },
    RemoveConnection {
        host_id: String,
        connection_id: String,
    },
    ProbeHost {
        request_id: RequestId,
        config: Value,
    },
    RefreshHost {
        host_id: String,
    },
    RefreshHosts,
    DiscoverLocalDaemon {
        explicit: bool,
    },
    SetAppVisible {
        visible: bool,
    },
    #[cfg(any(target_os = "android", target_os = "ios"))]
    NetworkChanged,
    SaveState {
        key: String,
        value: Value,
        ack: Option<RequestId>,
    },
    Shutdown,
}

/// Cloneable, non-blocking command handle. Every method returns immediately.
#[derive(Clone)]
pub struct CoreHandle {
    commands: mpsc::UnboundedSender<Command>,
    state_dir: Arc<PathBuf>,
}

const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

impl CoreHandle {
    fn send(&self, command: Command) {
        // A closed channel means the core is shutting down; there is nobody left to answer.
        let _ = self.commands.send(command);
    }

    /// Runs a local embedded-Tailscale operation; never sends a daemon RPC.
    pub fn tailnet_request(&self, message: Value) -> RequestId {
        let request_id = requested_id(&message);
        self.send(Command::Tailnet {
            request_id: request_id.clone(),
            message,
        });
        request_id
    }

    /// Fetches a bounded image/icon. Same-origin daemon resources use that host's selected
    /// network; unrelated web resources never receive daemon credentials.
    pub fn host_http_get(&self, host_id: &str, url: &str, max_bytes: usize) -> RequestId {
        let request_id = ids::new_id();
        self.send(Command::HostHttp {
            host_id: host_id.to_owned(),
            request_id: request_id.clone(),
            url: url.to_owned(),
            max_bytes,
            reply: None,
            cancel: tokio_util::sync::CancellationToken::new(),
        });
        request_id
    }

    /// Loads icon/website bytes without daemon credentials, including every redirect and
    /// HTML-discovered candidate. Hostname routing still uses the selected host network.
    /// Dropping this future cancels its socket; no GUI response event is posted.
    pub async fn host_http_get_uncredentialed(
        &self,
        host_id: &str,
        url: &str,
        max_bytes: usize,
    ) -> Result<HostHttpResponse, CoreError> {
        let cancel = tokio_util::sync::CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        let (reply, response) = tokio::sync::oneshot::channel();
        self.send(Command::HostHttp {
            host_id: host_id.to_owned(),
            request_id: ids::new_id(),
            url: url.to_owned(),
            max_bytes,
            reply: Some(reply),
            cancel,
        });
        response
            .await
            .map_err(|_| CoreError::new("CORE_CLOSED", "Client runtime closed", false))?
    }

    /// Sends one correlated request. A string `requestId` in `message` is used verbatim and must
    /// not match an active request or observation.
    pub fn request(&self, host_id: &str, message: Value, response_type: &str) -> RequestId {
        let timeout = psess_client::default_operation_timeout(
            message["type"].as_str().unwrap_or_default(),
            DEFAULT_REQUEST_TIMEOUT,
        );
        self.request_with_timeout(host_id, message, response_type, Some(timeout))
    }

    /// [`CoreHandle::request`] with an explicit deadline; `None` waits without a deadline.
    pub fn request_with_timeout(
        &self,
        host_id: &str,
        message: Value,
        response_type: &str,
        timeout: Option<Duration>,
    ) -> RequestId {
        self.queue_request(host_id, None, message, response_type, timeout)
    }

    /// Only send on the already admitted connection that supplied the displayed settings.
    /// Never wait for a replacement connection to accept a sensitive change.
    pub fn request_on_connection(
        &self,
        host_id: &str,
        generation: u64,
        message: Value,
        response_type: &str,
    ) -> RequestId {
        self.queue_request(
            host_id,
            Some(generation),
            message,
            response_type,
            Some(DEFAULT_REQUEST_TIMEOUT),
        )
    }

    fn queue_request(
        &self,
        host_id: &str,
        generation: Option<u64>,
        message: Value,
        response_type: &str,
        timeout: Option<Duration>,
    ) -> RequestId {
        let request_id = requested_id(&message);
        self.send(Command::Request {
            host_id: host_id.to_owned(),
            generation,
            request_id: request_id.clone(),
            message,
            response_type: response_type.to_owned(),
            timeout,
        });
        request_id
    }

    /// Owned observation restored after every reconnect; release it with `cancel_request`.
    pub fn observe(&self, host_id: &str, message: Value, response_type: &str) -> RequestId {
        let request_id = ids::new_id();
        self.send(Command::Observe {
            host_id: host_id.to_owned(),
            request_id: request_id.clone(),
            message,
            response_type: response_type.to_owned(),
        });
        request_id
    }

    pub fn cancel_request(&self, request_id: &str) {
        self.send(Command::Cancel {
            request_id: request_id.to_owned(),
        });
    }

    /// Fire-and-forget session message without correlation.
    pub fn notify(&self, host_id: &str, message: Value) {
        self.send(Command::Notify {
            host_id: host_id.to_owned(),
            message,
        });
    }

    /// Sends raw PTY bytes in order, bound to the currently acknowledged observation.
    /// A reconnect must not reuse an old stream's slot for pending input.
    pub fn terminal_input(&self, host_id: &str, subscription_id: &str, data: &[u8]) {
        self.send(Command::TerminalInput {
            host_id: host_id.to_owned(),
            subscription_id: subscription_id.to_owned(),
            data: data.to_vec(),
        });
    }

    /// Adds a host, or replaces and activates the saved connection with the same `id`.
    pub fn connect_host(&self, config: Value) {
        self.send(Command::ConnectHost { config });
    }

    /// Closes the host's connection and stops reconnecting; the host stays saved.
    /// `connect_host` with one of its connections or `refresh_host` connects it again.
    pub fn disconnect_host(&self, host_id: &str) {
        self.send(Command::DisconnectHost {
            host_id: host_id.to_owned(),
        });
    }

    /// Removes the saved host (Flutter `removeHost`). Tab close guards are the caller's.
    pub fn remove_host(&self, host_id: &str) {
        self.send(Command::RemoveHost {
            host_id: host_id.to_owned(),
        });
    }

    /// Flutter `removeConnection`: the last connection removes the host.
    pub fn remove_connection(&self, host_id: &str, connection_id: &str) {
        self.send(Command::RemoveConnection {
            host_id: host_id.to_owned(),
            connection_id: connection_id.to_owned(),
        });
    }

    /// Tests a `HostConfig` with a throwaway connection that must answer hello (host dialog).
    /// Answered by `Response { host_id: "", Ok(server_info) | Err }`; nothing is saved.
    pub fn probe_host(&self, config: Value) -> RequestId {
        let request_id = ids::new_id();
        self.send(Command::ProbeHost {
            request_id: request_id.clone(),
            config,
        });
        request_id
    }

    /// The application-support directory the core persists into.
    pub fn state_dir(&self) -> PathBuf {
        self.state_dir.as_ref().clone()
    }

    pub fn refresh_host(&self, host_id: &str) {
        self.send(Command::RefreshHost {
            host_id: host_id.to_owned(),
        });
    }

    pub fn refresh_hosts(&self) {
        self.send(Command::RefreshHosts);
    }

    pub fn discover_local_daemon(&self) {
        self.send(Command::DiscoverLocalDaemon { explicit: false });
    }

    /// Restore a previously removed local connection and discover the daemon.
    pub fn connect_local_daemon(&self) {
        self.send(Command::DiscoverLocalDaemon { explicit: true });
    }

    pub fn set_app_visible(&self, visible: bool) {
        self.send(Command::SetAppVisible { visible });
    }

    /// Re-evaluate host connections after the OS reports a changed network path.
    pub fn network_changed(&self) {
        #[cfg(any(target_os = "android", target_os = "ios"))]
        self.send(Command::NetworkChanged);
    }

    pub fn save_state(&self, key: &str, value: Value) {
        self.send(Command::SaveState {
            key: key.to_owned(),
            value,
            ack: None,
        });
    }

    /// [`CoreHandle::save_state`] answered by a `Response { host_id: "" }` once durable.
    pub fn save_state_flushed(&self, key: &str, value: Value) -> RequestId {
        let request_id = ids::new_id();
        self.send(Command::SaveState {
            key: key.to_owned(),
            value,
            ack: Some(request_id.clone()),
        });
        request_id
    }

    /// Runs an SDK operation with the host's admitted client on the core runtime.
    pub fn operation<F, Fut>(&self, host_id: &str, f: F) -> RequestId
    where
        F: FnOnce(Arc<psess_client::DaemonClient>) -> Fut + Send + 'static,
        Fut: Future<Output = anyhow::Result<Value>> + Send + 'static,
    {
        let request_id = ids::new_id();
        let run: Operation = Box::new(move |client| Box::pin(f(client)));
        self.send(Command::Operation {
            host_id: host_id.to_owned(),
            request_id: request_id.clone(),
            run,
        });
        request_id
    }
}

fn requested_id(message: &Value) -> RequestId {
    match message.get("requestId") {
        Some(Value::String(id)) if !id.is_empty() => id.clone(),
        _ => ids::new_id(),
    }
}

/// The running core. Dropping it saves pending state and closes connections, without
/// stopping any daemon. Native drop waits up to three seconds for the core thread.
pub struct GuiCore {
    handle: CoreHandle,
    queue: Arc<EventQueue>,
    #[cfg(not(target_arch = "wasm32"))]
    thread: Option<std::thread::JoinHandle<()>>,
    #[cfg(not(target_arch = "wasm32"))]
    done: std_mpsc::Receiver<()>,
    #[cfg(target_arch = "wasm32")]
    local: tokio::task::LocalSet,
    #[cfg(target_arch = "wasm32")]
    runtime: tokio::runtime::Runtime,
    #[cfg(target_arch = "wasm32")]
    done: tokio::sync::oneshot::Receiver<()>,
}

impl GuiCore {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn start(config: CoreConfig, wake: Arc<dyn Fn() + Send + Sync>) -> anyhow::Result<GuiCore> {
        #[cfg(any(target_os = "android", target_os = "ios"))]
        anyhow::ensure!(
            config.state_dir.is_absolute(),
            "Cannot resolve the application support directory"
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .thread_name("psess-gui-core-io")
            .build()?;
        let state_dir = config.state_dir.clone();
        let queue = Arc::new(EventQueue::new(wake));
        let (commands, receiver) = mpsc::unbounded_channel();
        let (done_tx, done) = std_mpsc::channel();
        let events = queue.clone();
        let thread = std::thread::Builder::new()
            .name("psess-gui-core".into())
            .spawn(move || {
                let local = tokio::task::LocalSet::new();
                local.block_on(&rt, runtime::run(config, events, receiver));
                drop(local);
                rt.shutdown_timeout(Duration::from_millis(500));
                let _ = done_tx.send(());
            })?;
        Ok(GuiCore {
            handle: CoreHandle {
                commands,
                state_dir: Arc::new(state_dir),
            },
            queue,
            thread: Some(thread),
            done,
        })
    }

    /// Starts the core on the page thread, connecting only to `/ws` on the page's origin.
    #[cfg(target_arch = "wasm32")]
    pub fn start(
        mut config: CoreConfig,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> anyhow::Result<Self> {
        config.default_endpoint = Some(host_config::browser_endpoint()?.to_owned());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let local = tokio::task::LocalSet::new();
        let state_dir = Arc::new(config.state_dir.clone());
        let queue = Arc::new(EventQueue::new(wake));
        let (commands, receiver) = mpsc::unbounded_channel();
        let (complete, done) = tokio::sync::oneshot::channel();
        let events = queue.clone();
        local.spawn_local(async move {
            runtime::run(config, events, receiver).await;
            let _ = complete.send(());
        });
        Ok(Self {
            handle: CoreHandle {
                commands,
                state_dir,
            },
            queue,
            local,
            runtime,
            done,
        })
    }

    /// Runs ready tasks and due timers without waiting for I/O. Call on GUI signals and
    /// a short repeating timer; the timer also drives Tokio deadlines without a browser event.
    #[cfg(target_arch = "wasm32")]
    pub fn turn(&self) {
        self.runtime
            .block_on(self.local.run_until(tokio::task::yield_now()));
    }

    pub fn handle(&self) -> CoreHandle {
        self.handle.clone()
    }

    /// Stages one FIFO chunk without holding the queue lock during dispatch.
    /// A later push to an empty queue wakes it independently.
    pub fn stage_events(&mut self, output: &mut Vec<CoreEvent>) -> EventStage {
        self.queue.stage(output)
    }
}

impl Drop for GuiCore {
    fn drop(&mut self) {
        self.handle.send(Command::Shutdown);
        #[cfg(not(target_arch = "wasm32"))]
        if self.done.recv_timeout(Duration::from_secs(3)).is_ok()
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
        // FIFO shutdown only drains ready commands and synchronous localStorage writes.
        // Browser sockets are cancelled, never awaited; there is no I/O or timer to wait for.
        #[cfg(target_arch = "wasm32")]
        let _ = self.runtime.block_on(self.local.run_until(&mut self.done));
    }
}

#[cfg(test)]
mod terminal_input_tests {
    use super::*;

    #[test]
    fn raw_terminal_input_keeps_bytes_and_enqueue_order() {
        let (commands, mut receiver) = mpsc::unbounded_channel();
        let handle = CoreHandle {
            commands,
            state_dir: Arc::new(PathBuf::new()),
        };
        handle.terminal_input("host", "subscription", &[27, b'[', b'M', 96, 133, 37]);
        handle.terminal_input("host", "subscription", b"next");
        for expected in [&[27, b'[', b'M', 96, 133, 37][..], &b"next"[..]] {
            let Command::TerminalInput {
                host_id,
                subscription_id,
                data,
            } = receiver.try_recv().unwrap()
            else {
                panic!("expected terminal input");
            };
            assert_eq!(host_id, "host");
            assert_eq!(subscription_id, "subscription");
            assert_eq!(data, expected);
        }
    }
}
